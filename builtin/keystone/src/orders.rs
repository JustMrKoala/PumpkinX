//! Buy and sell orders (/order). A buy order takes the full price from the buyer and holds it:
//! sellers are paid out of that pot, and cancelling refunds what is left. A sell order is the
//! reverse: it holds the items, buyers pay the seller directly, and cancelling hands back what
//! is left. Money and items of an order always exist exactly once. Stored in orders.yml, the
//! same file the Java version uses.

use crate::core::{self, now_millis, send, uuid_of, with, State, Tell};
use crate::items;
use crate::menu::{self, act, Page};
use crate::yaml::Yaml;
use pumpkin_plugin_api::common::ClickType;
use pumpkin_plugin_api::{Item, Player};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Buy,
    Sell,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Buy => "BUY",
            Kind::Sell => "SELL",
        }
    }

    fn other(self) -> Kind {
        match self {
            Kind::Buy => Kind::Sell,
            Kind::Sell => Kind::Buy,
        }
    }
}

#[derive(Clone)]
pub struct Order {
    pub id: u32,
    pub kind: Kind,
    /// Who made the order: the buyer of a buy order, the seller of a sell order.
    pub owner: String,
    pub owner_name: String,
    /// The item as the config files write it, like "BLAZE_ROD".
    pub item: String,
    pub amount: u32,
    pub price: f64,
    pub created: i64,
    pub remaining: u32,
    /// Money held for a buy order, always the price of what is still missing.
    pub escrow: f64,
}

#[derive(Default)]
pub struct Orders {
    pub list: BTreeMap<u32, Order>,
    /// Bought items waiting for /order claim, per player and item.
    pub claims: HashMap<String, BTreeMap<String, u32>>,
    next_id: u32,
}

fn path(folder: &str) -> String {
    format!("{folder}/orders.yml")
}

impl Orders {
    pub fn load(folder: &str) -> Orders {
        let y = Yaml::load(&path(folder), None);
        let mut o = Orders { next_id: y.i64("next-id", 1).max(1) as u32, ..Default::default() };
        for key in y.keys("orders") {
            let p = |k: &str| format!("orders.{key}.{k}");
            let item = y.str(&p("item"), "");
            let Ok(id) = key.parse::<u32>() else {
                core::warn(&format!("Order {key} in orders.yml has a broken id and was not loaded."));
                continue;
            };
            if item_key(&item).is_none() {
                core::warn(&format!("Order {key} in orders.yml has an unknown item and was not loaded."));
                continue;
            }
            let kind = if y.str(&p("type"), "BUY").eq_ignore_ascii_case("SELL") { Kind::Sell } else { Kind::Buy };
            o.list.insert(id, Order {
                id,
                kind,
                owner: y.str(&p("buyer"), ""),
                owner_name: y.str(&p("buyer-name"), "?"),
                item: items::material_of(&items::key_of(&item)),
                amount: y.i64(&p("amount"), 0).max(0) as u32,
                price: y.f64(&p("price"), 0.0),
                created: y.i64(&p("created"), 0),
                remaining: y.i64(&p("remaining"), 0).max(0) as u32,
                escrow: y.f64(&p("escrow"), 0.0),
            });
            o.next_id = o.next_id.max(id + 1);
        }
        for player in y.keys("claims") {
            let waiting: BTreeMap<String, u32> = y
                .keys(&format!("claims.{player}"))
                .into_iter()
                .filter(|item| item_key(item).is_some())
                .map(|item| {
                    let n = y.i64(&format!("claims.{player}.{item}"), 0).max(0) as u32;
                    (items::material_of(&items::key_of(&item)), n)
                })
                .filter(|(_, n)| *n > 0)
                .collect();
            if !waiting.is_empty() {
                o.claims.insert(player, waiting);
            }
        }
        o
    }

    pub fn save(&self, folder: &str) {
        let mut y = Yaml::empty(&path(folder));
        y.set_i64("next-id", i64::from(self.next_id));
        for o in self.list.values() {
            let p = |k: &str| format!("orders.{}.{k}", o.id);
            y.set_str(&p("type"), o.kind.name());
            y.set_str(&p("buyer"), &o.owner);
            y.set_str(&p("buyer-name"), &o.owner_name);
            y.set_str(&p("item"), &o.item);
            y.set_i64(&p("amount"), i64::from(o.amount));
            y.set_i64(&p("remaining"), i64::from(o.remaining));
            y.set_f64(&p("price"), o.price);
            y.set_f64(&p("escrow"), o.escrow);
            y.set_i64(&p("created"), o.created);
        }
        for (player, waiting) in &self.claims {
            for (item, n) in waiting {
                y.set_i64(&format!("claims.{player}.{item}"), i64::from(*n));
            }
        }
        y.save();
    }

    /// The best deal first: the highest price for buy orders, the lowest for sell orders.
    fn open(&self, kind: Kind, filter: Option<&str>) -> Vec<Order> {
        let mut out: Vec<Order> = self.list.values().filter(|o| o.kind == kind && filter.is_none_or(|f| o.item == f)).cloned().collect();
        out.sort_by(|a, b| {
            let by_price = a.price.total_cmp(&b.price);
            (if kind == Kind::Buy { by_price.reverse() } else { by_price }).then(a.id.cmp(&b.id))
        });
        out
    }

    fn of(&self, owner: &str) -> Vec<Order> {
        self.list.values().filter(|o| o.owner == owner).cloned().collect()
    }

    fn waiting(&self, owner: &str) -> u32 {
        self.claims.get(owner).map_or(0, |w| w.values().sum())
    }

    fn add_claim(&mut self, owner: &str, item: &str, n: u32) {
        if n > 0 {
            *self.claims.entry(owner.to_string()).or_default().entry(item.to_string()).or_default() += n;
        }
    }
}

impl State {
    fn order_setting(&self, key: &str, def: f64) -> f64 {
        self.config.f64(&format!("orders.{key}"), def)
    }

    /// Saves after every money movement, together with the balances. Otherwise a crash could
    /// bring back a paid balance while the order still holds the same money.
    fn orders_changed(&mut self) {
        self.orders.save(&self.folder);
        crate::data::save(self);
        self.players_dirty = false;
    }
}

/// The registry key of an item that can be traded, or None.
fn item_key(name: &str) -> Option<String> {
    let key = items::key_of(name);
    let item = Item::from_registry_key(&key)?;
    (item != Item::Air).then_some(key)
}

/// "BLAZE_ROD" becomes "Blaze rod".
pub fn item_name(item: &str) -> String {
    let n = item.to_lowercase().replace('_', " ");
    let mut c = n.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or(n)
}

/// Orders are for plain items: a renamed or damaged item must never count as the real thing.
fn template(item: &str) -> pumpkin_plugin_api::ItemStack {
    items::make(item, 1)
}

fn have(p: &Player, item: &str) -> u32 {
    items::count(p, &template(item))
}

fn give(p: &Player, item: &str, n: u32) -> u32 {
    if n == 0 {
        return 0;
    }
    items::give(p, &template(item), n)
}

fn max_stack(item: &str) -> u32 {
    u32::from(template(item).get_max_count().max(1))
}

type Refusal = (&'static str, Vec<(&'static str, String)>);

fn refuse(p: &Player, (key, kv): Refusal) {
    let kv: Vec<(&str, &str)> = kv.iter().map(|(k, v)| (*k, v.as_str())).collect();
    send(p, key, &kv);
}

/// Checks what buy and sell orders share. Returns the rounded price.
fn validate(s: &State, owner: &str, amount: i64, price: Option<f64>) -> Result<f64, Refusal> {
    let max_amount = s.order_setting("max-amount", 100_000.0) as i64;
    if amount < 1 || amount > max_amount {
        return Err(("order.bad-amount", vec![("max", max_amount.to_string())]));
    }
    let (min, max) = (s.order_setting("min-price", 0.01), s.order_setting("max-price", 1_000_000.0));
    let Some(price) = price.map(|v| s.round(v)).filter(|v| *v > 0.0 && *v >= min && *v <= max) else {
        return Err(("order.bad-price", vec![("min", s.format(min)), ("max", s.format(max))]));
    };
    let limit = s.order_setting("max-per-player", 10.0) as usize;
    if s.orders.of(owner).len() >= limit {
        return Err(("order.too-many", vec![("max", limit.to_string())]));
    }
    Ok(price)
}

pub fn create(p: &Player, item: &str, amount: i64, price: Option<f64>) {
    let Some(key) = item_key(item) else { return send(p, "order.unknown-item", &[]) };
    let item = items::material_of(&key);
    let (id, name) = (uuid_of(p), p.get_name());
    let result = with(|s| {
        let price = validate(s, &id, amount, price)?;
        let amount = amount as u32;
        let total = s.round(price * f64::from(amount));
        if !s.withdraw(&id, total) {
            return Err(("order.cannot-pay", vec![("total", s.format(total)), ("balance", s.format(s.balance(&id)))]));
        }
        let order_id = s.orders.next_id;
        s.orders.next_id += 1;
        s.orders.list.insert(order_id, Order { id: order_id, kind: Kind::Buy, owner: id.clone(), owner_name: name, item: item.clone(), amount, price, created: now_millis(), remaining: amount, escrow: total });
        s.orders_changed();
        Ok((order_id, s.format(price), s.format(total)))
    });
    match result {
        Ok((order_id, price, total)) => send(p, "order.created", &[("id", &order_id.to_string()), ("amount", &amount.to_string()), ("item", &item_name(&item)), ("price", &price), ("total", &total)]),
        Err(refusal) => refuse(p, refusal),
    }
}

/// Creates a sell order: the items leave the inventory now and are held until sold or cancelled.
pub fn offer(p: &Player, item: &str, amount: i64, price: Option<f64>) {
    let Some(key) = item_key(item) else { return send(p, "order.unknown-item", &[]) };
    let item = items::material_of(&key);
    let id = uuid_of(p);
    if let Err(refusal) = with(|s| validate(s, &id, amount, price)) {
        return refuse(p, refusal);
    }
    let carried = have(p, &item);
    if i64::from(carried) < amount {
        return send(p, "order.not-enough-items", &[("item", &item_name(&item)), ("have", &carried.to_string())]);
    }
    let amount = amount as u32;
    items::remove(p, &template(&item), amount);
    let name = p.get_name();
    let (order_id, price) = with(|s| {
        let price = price.map(|v| s.round(v)).unwrap_or_default();
        let order_id = s.orders.next_id;
        s.orders.next_id += 1;
        s.orders.list.insert(order_id, Order { id: order_id, kind: Kind::Sell, owner: id.clone(), owner_name: name, item: item.clone(), amount, price, created: now_millis(), remaining: amount, escrow: 0.0 });
        s.orders_changed();
        (order_id, s.format(price))
    });
    send(p, "order.offered", &[("id", &order_id.to_string()), ("amount", &amount.to_string()), ("item", &item_name(&item)), ("price", &price)]);
}

/// Buys up to `wanted` items from a sell order. Stops at what is left and what the buyer can pay.
pub fn buy(p: &Player, order_id: u32, wanted: u32) {
    let id = uuid_of(p);
    let result = with(|s| {
        let Some(o) = s.orders.list.get(&order_id).cloned() else { return Err(("order.unknown", vec![("id", order_id.to_string())])) };
        if o.kind != Kind::Sell {
            return Err(("order.is-buy-order", vec![("id", order_id.to_string())]));
        }
        if o.owner == id {
            return Err(("order.own-order", vec![]));
        }
        let balance = s.balance(&id);
        let affordable = (balance / o.price + 1e-9).floor().max(0.0) as u32;
        let n = wanted.min(o.remaining).min(affordable);
        let total = s.round(o.price * f64::from(n.max(1)));
        if n == 0 || !s.withdraw(&id, total) {
            return Err(("order.cannot-pay", vec![("total", s.format(total)), ("balance", s.format(balance))]));
        }
        if !s.deposit(&o.owner, total) {
            s.deposit(&id, total);
            return Err(("order.owner-full", vec![]));
        }
        let left = o.remaining - n;
        if left == 0 {
            s.orders.list.remove(&order_id);
        } else if let Some(o) = s.orders.list.get_mut(&order_id) {
            o.remaining = left;
        }
        s.orders_changed();
        Ok((o, n, left, s.format(total)))
    });
    let (o, n, left, money) = match result {
        Ok(v) => v,
        Err(refusal) => return refuse(p, refusal),
    };
    let missing = give(p, &o.item, n);
    if missing > 0 {
        with(|s| {
            s.orders.add_claim(&id, &o.item, missing);
            s.orders_changed();
        });
    }
    let (amount, item) = (n.to_string(), item_name(&o.item));
    send(p, if missing > 0 { "order.bought-claim" } else { "order.bought" }, &[("amount", &amount), ("item", &item), ("seller", &o.owner_name), ("money", &money)]);
    if let Some(seller) = core::player_by_uuid(&o.owner) {
        send(&seller, "order.offer-sold", &[("amount", &amount), ("item", &item), ("buyer", &p.get_name()), ("money", &money)]);
        if left == 0 {
            send(&seller, "order.offer-filled", &[("id", &o.id.to_string())]);
        }
    }
}

/// Sells up to `wanted` items to a buy order. Stops at what the order needs and the seller carries.
pub fn sell(p: &Player, order_id: u32, wanted: u32) {
    let id = uuid_of(p);
    let order = with(|s| {
        let o = s.orders.list.get(&order_id).cloned().ok_or(("order.unknown", vec![("id", order_id.to_string())]))?;
        if o.kind != Kind::Buy {
            return Err(("order.is-sell-order", vec![("id", order_id.to_string())]));
        }
        if o.owner == id {
            return Err(("order.own-order", vec![]));
        }
        Ok(o)
    });
    let o = match order {
        Ok(o) => o,
        Err(refusal) => return refuse(p, refusal),
    };
    let n = wanted.min(o.remaining).min(have(p, &o.item));
    if n == 0 {
        return send(p, "order.nothing-to-sell", &[("item", &item_name(&o.item))]);
    }
    items::remove(p, &template(&o.item), n);
    let paid = with(|s| {
        // Filling the order pays out the whole pot, so no rounding dust can stay behind.
        let fills = n == o.remaining;
        let payout = if fills { o.escrow } else { o.escrow.min(s.round(o.price * f64::from(n))) };
        if !s.deposit(&id, payout) {
            return None;
        }
        let escrow = s.round(o.escrow - payout);
        if fills {
            s.orders.list.remove(&order_id);
        } else if let Some(order) = s.orders.list.get_mut(&order_id) {
            order.escrow = escrow;
            order.remaining -= n;
        }
        s.orders_changed();
        Some((s.format(payout), fills))
    });
    let Some((money, filled)) = paid else {
        give(p, &o.item, n);
        return send(p, "order.seller-full", &[]);
    };
    let buyer = core::player_by_uuid(&o.owner);
    let missing = buyer.as_ref().map_or(n, |b| give(b, &o.item, n));
    if missing > 0 {
        with(|s| {
            s.orders.add_claim(&o.owner, &o.item, missing);
            s.orders_changed();
        });
    }
    let (amount, item) = (n.to_string(), item_name(&o.item));
    send(p, "order.sold", &[("amount", &amount), ("item", &item), ("buyer", &o.owner_name), ("money", &money)]);
    if let Some(b) = buyer {
        send(&b, if missing > 0 { "order.delivered-claim" } else { "order.delivered" }, &[("amount", &amount), ("item", &item), ("seller", &p.get_name()), ("id", &o.id.to_string())]);
        if filled {
            send(&b, "order.filled", &[("id", &o.id.to_string())]);
        }
    }
}

/// Stops an order. What it still holds, money or items, goes back to its maker.
pub fn cancel(by: &Player, order_id: u32) {
    let id = uuid_of(by);
    let admin = by.has_permission("keystone.order.admin");
    let result = with(|s| {
        let o = s.orders.list.get(&order_id).cloned().ok_or(("order.unknown", vec![("id", order_id.to_string())]))?;
        if o.owner != id && !admin {
            return Err(("order.not-yours", vec![]));
        }
        if o.kind == Kind::Buy {
            // The order only goes away once the money is safely back.
            if !s.deposit(&o.owner, o.escrow) {
                return Err(("order.refund-failed", vec![("money", s.format(o.escrow))]));
            }
        }
        s.orders.list.remove(&order_id);
        s.orders_changed();
        Ok((o.clone(), s.format(o.escrow)))
    });
    let (o, money) = match result {
        Ok(v) => v,
        Err(refusal) => return refuse(by, refusal),
    };
    let own = o.owner == id;
    let maker = core::player_by_uuid(&o.owner);
    let oid = o.id.to_string();
    if o.kind == Kind::Sell {
        let missing = maker.as_ref().map_or(o.remaining, |m| give(m, &o.item, o.remaining));
        if missing > 0 {
            with(|s| {
                s.orders.add_claim(&o.owner, &o.item, missing);
                s.orders_changed();
            });
        }
        send(by, "order.offer-cancelled", &[("id", &oid), ("amount", &o.remaining.to_string()), ("item", &item_name(&o.item))]);
        if let Some(m) = maker.filter(|_| !own || missing > 0) {
            send(&m, "order.offer-returned", &[("id", &oid), ("amount", &missing.to_string())]);
        }
        return;
    }
    send(by, "order.cancelled", &[("id", &oid), ("money", &money)]);
    if let Some(m) = maker.filter(|_| !own) {
        send(&m, "order.cancelled-by-admin", &[("id", &oid), ("money", &money)]);
    }
}

/// Hands over waiting items, as many as fit.
pub fn claim(p: &Player) {
    let id = uuid_of(p);
    let Some(waiting) = with(|s| s.orders.claims.remove(&id)) else { return send(p, "order.nothing-to-claim", &[]) };
    let mut given = 0;
    let mut left = BTreeMap::new();
    for (item, n) in waiting {
        let missing = give(p, &item, n);
        given += n - missing;
        if missing > 0 {
            left.insert(item, missing);
        }
    }
    let still = with(|s| {
        if !left.is_empty() {
            s.orders.claims.insert(id.clone(), left);
        }
        s.orders_changed();
        s.orders.waiting(&id)
    });
    send(p, if still > 0 { "order.claimed-some" } else { "order.claimed" }, &[("amount", &given.to_string()), ("left", &still.to_string())]);
}

pub fn notify_waiting(p: &Player) {
    let waiting = with(|s| s.orders.waiting(&uuid_of(p)));
    if waiting > 0 {
        send(p, "order.waiting", &[("amount", &waiting.to_string())]);
    }
}

// ---- menus ----

fn icon(o: &Order, extra: &[String]) -> pumpkin_plugin_api::ItemStack {
    let buy = o.kind == Kind::Buy;
    let (price, escrow) = with(|s| (s.format(o.price), s.format(o.escrow)));
    let (remaining, amount) = (o.remaining.to_string(), o.amount.to_string());
    let mut lore = vec![
        core::msg(if buy { "order.lore-id" } else { "order.lore-id-sell" }, &[("id", &o.id.to_string())]),
        core::msg(if buy { "order.lore-buyer" } else { "order.lore-seller" }, &[("buyer", &o.owner_name)]),
        core::msg(if buy { "order.lore-price" } else { "order.lore-cost" }, &[("price", &price)]),
        core::msg(if buy { "order.lore-progress" } else { "order.lore-stock" }, &[("remaining", &remaining), ("amount", &amount)]),
    ];
    if buy {
        lore.push(core::msg("order.lore-escrow", &[("money", &escrow)]));
    }
    lore.push(String::new());
    lore.extend_from_slice(extra);
    items::icon(&o.item.to_lowercase(), &format!("<white>{}", item_name(&o.item)), &lore)
}

fn trade(p: &Player, o: &Order, amount: u32) {
    match o.kind {
        Kind::Buy => sell(p, o.id, amount),
        Kind::Sell => buy(p, o.id, amount),
    }
}

pub fn browse(filter: Option<String>, kind: Kind) -> menu::Builder {
    let current = Rc::new(Cell::new(0usize));
    Rc::new(move |p: &Player| {
        let id = uuid_of(p);
        let admin = p.has_permission("keystone.order.admin");
        let list = with(|s| s.orders.open(kind, filter.as_deref()));
        let mut page = Page::new(&core::msg("order.title", &[]), 6).player_menu();
        let back = browse(filter.clone(), kind);
        let entries = list.into_iter().map(|o| {
            let mut extra = Vec::new();
            if o.owner == id {
                extra.push(core::msg("order.lore-yours", &[]));
            } else if o.kind == Kind::Buy {
                extra.push(core::msg("order.lore-have", &[("amount", &have(p, &o.item).to_string())]));
                extra.extend(["order.lore-sell-stack", "order.lore-sell-all", "order.lore-sell-amount"].map(|k| core::msg(k, &[])));
            } else {
                extra.extend(["order.lore-buy-stack", "order.lore-buy-all", "order.lore-buy-amount"].map(|k| core::msg(k, &[])));
            }
            if admin {
                extra.push(core::msg("order.lore-admin-cancel", &[]));
            }
            let it = icon(&o, &extra);
            let (mine, back) = (o.owner == id, back.clone());
            (it, act(move |pl, click| {
                if admin && click == ClickType::ShiftRight {
                    cancel(pl, o.id);
                    return menu::refresh(pl);
                }
                if mine {
                    return menu::open(pl, mine_menu(Some(back.clone())));
                }
                let node = if o.kind == Kind::Buy { "keystone.order.sell" } else { "keystone.order.buy" };
                if !pl.has_permission(node) {
                    return send(pl, "general.no-permission", &[]);
                }
                if menu::is_right(click) {
                    let question = core::msg(if o.kind == Kind::Buy { "order.ask-amount" } else { "order.ask-amount-buy" }, &[]);
                    let (o, back) = (o.clone(), back.clone());
                    return menu::ask(pl, &question, "", Some(back), move |pl, text| match text.trim().parse::<u32>() {
                        Ok(n) if n > 0 => trade(pl, &o, n),
                        _ => send(pl, if o.kind == Kind::Buy { "order.usage-sell" } else { "order.usage-buy" }, &[]),
                    });
                }
                trade(pl, &o, if menu::is_shift(click) { u32::MAX } else { max_stack(&o.item) });
                menu::refresh(pl);
            }))
        }).collect();
        menu::paged(&mut page, entries, current.clone());

        let (count, waiting) = with(|s| (s.orders.of(&id).len(), s.orders.waiting(&id)));
        page.show(46, items::icon("book", &core::msg("order.button-help", &[]), &[core::msg("order.help-lore", &[]), core::msg("order.help-lore-sell", &[])]));
        let b = back.clone();
        page.button(47, items::icon("chest", &core::msg("order.button-mine", &[]), &[core::msg("order.mine-lore", &[("count", &count.to_string())])]), move |pl, _| menu::open(pl, mine_menu(Some(b.clone()))));
        let (switch_icon, showing) = if kind == Kind::Buy { ("hopper", "order.button-showing-buy") } else { ("dropper", "order.button-showing-sell") };
        let f = filter.clone();
        page.button(49, items::icon(switch_icon, &core::msg(showing, &[]), &[core::msg("order.switch-lore", &[])]), move |pl, _| menu::open(pl, browse(f.clone(), kind.other())));
        page.button(51, items::icon(if waiting > 0 { "ender_chest" } else { "barrel" }, &core::msg("order.button-claim", &[]), &[core::msg("order.claim-lore", &[("amount", &waiting.to_string())])]), |pl, _| {
            claim(pl);
            menu::refresh(pl);
        });
        page.button(52, items::icon("clock", &core::msg("order.button-refresh", &[]), &[]), |pl, _| menu::refresh(pl));
        page
    })
}

fn mine_menu(back: Option<menu::Builder>) -> menu::Builder {
    let current = Rc::new(Cell::new(0usize));
    Rc::new(move |p: &Player| {
        let id = uuid_of(p);
        let mut page = Page::new(&core::msg("order.mine-title", &[]), 6).player_menu().parent(back.clone().or_else(|| Some(browse(None, Kind::Buy))));
        let list = with(|s| s.orders.of(&id));
        let entries = list.into_iter().map(|o| {
            let it = icon(&o, &[core::msg(if o.kind == Kind::Buy { "order.lore-cancel" } else { "order.lore-cancel-sell" }, &[])]);
            (it, act(move |pl, click| {
                // Stopping ends the order, so it takes a deliberate shift click.
                if menu::is_shift(click) {
                    cancel(pl, o.id);
                    menu::refresh(pl);
                }
            }))
        }).collect();
        menu::paged(&mut page, entries, current.clone());
        page
    })
}

// ---- command ----

fn allowed(p: &Player, node: &str) -> bool {
    p.has_permission(node) || {
        send(p, "general.no-permission", &[]);
        false
    }
}

/// "all" or nothing means as many as possible.
fn amount_arg(arg: Option<&String>) -> Option<u32> {
    match arg {
        None => Some(u32::MAX),
        Some(a) if a.eq_ignore_ascii_case("all") => Some(u32::MAX),
        Some(a) => a.parse::<u32>().ok().filter(|n| *n > 0),
    }
}

pub fn order_cmd(sender: &dyn Tell, args: &[String]) {
    if !core::module("orders") {
        return send(sender, "general.module-disabled", &[("module", "orders")]);
    }
    let Some(p) = sender.player() else { return send(sender, "general.players-only", &[]) };
    let sub = args.first().map(|s| s.to_lowercase()).unwrap_or_default();
    let id_arg = || args.get(1).and_then(|a| a.parse::<u32>().ok());
    match sub.as_str() {
        "" => menu::open(&p, browse(None, Kind::Buy)),
        "create" | "offer" => {
            let (node, usage) = if sub == "create" { ("keystone.order.create", "order.usage-create") } else { ("keystone.order.offer", "order.usage-offer") };
            if !allowed(&p, node) {
                return;
            }
            let (Some(item), Some(amount), Some(price)) = (args.get(1), args.get(2).and_then(|a| a.parse::<i64>().ok()), args.get(3)) else {
                return send(&p, usage, &[]);
            };
            let price = with(|s| s.parse_amount(price));
            if sub == "create" { create(&p, item, amount, price) } else { offer(&p, item, amount, price) }
        }
        "sell" | "buy" => {
            let (node, usage) = if sub == "sell" { ("keystone.order.sell", "order.usage-sell") } else { ("keystone.order.buy", "order.usage-buy") };
            if !allowed(&p, node) {
                return;
            }
            let (Some(id), Some(amount)) = (id_arg(), amount_arg(args.get(2))) else { return send(&p, usage, &[]) };
            if sub == "sell" { sell(&p, id, amount) } else { buy(&p, id, amount) }
        }
        "cancel" => match id_arg() {
            Some(id) => cancel(&p, id),
            None => send(&p, "order.usage-cancel", &[]),
        },
        "claim" => claim(&p),
        "mine" => menu::open(&p, mine_menu(None)),
        "list" | "offers" => {
            let kind = if sub == "list" { Kind::Buy } else { Kind::Sell };
            let filter = match args.get(1) {
                Some(a) => match item_key(a) {
                    Some(key) => Some(items::material_of(&key)),
                    None => return send(&p, "order.unknown-item", &[]),
                },
                None => None,
            };
            menu::open(&p, browse(filter, kind));
        }
        _ => send(&p, "order.usage", &[]),
    }
}
