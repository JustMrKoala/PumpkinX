//! Notes (/withdraw and /deposit). Money becomes a player head that anyone can redeem with a
//! right click. The value is signed with HMAC SHA-256 in the format of the SmartWithdraw plugin,
//! so its notes keep working when `withdraw.secret` is the secret from its config.

use crate::core::{self, now_millis, send, uuid_of, with, Tell};
use crate::items;
use crate::text;
use base64::Engine;
use hmac::{Hmac, Mac};
use pumpkin_plugin_api::common::{Hand, NbtTag, NbtTree};
use pumpkin_plugin_api::events::InteractAction;
use pumpkin_plugin_api::{ItemStack, Player};
use sha2::Sha256;
use std::cell::RefCell;
use std::collections::HashMap;

/// Where Bukkit keeps plugin data on an item, and the keys SmartWithdraw writes there.
const NS: &str = "PublicBukkitValues";
const MARKER: &str = "smartwithdraw:smartwithdraw_note";
const VALUE: &str = "smartwithdraw:note_value";
const CURRENCY: &str = "smartwithdraw:note_currency";
const SIGNATURE: &str = "smartwithdraw:note_signature";
const CREATED: &str = "smartwithdraw:note_created";
/// The currency backed by the server economy. Points and experience notes have no counterpart.
const COINS: &str = "coins";
const DAY_MS: i64 = 86_400_000;
/// A click can arrive as more than one interaction. Later ones within this window are ignored.
const CLICK_WINDOW_MS: i64 = 150;
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

thread_local! {
    static LAST_WITHDRAW: RefCell<HashMap<String, i64>> = RefCell::new(HashMap::new());
    static LAST_CLICK: RefCell<HashMap<String, i64>> = RefCell::new(HashMap::new());
}

struct Note {
    value: i32,
    currency: String,
    created: i64,
}

enum Read {
    NotANote,
    Invalid,
    Note(Note),
}

/// The signing key: `withdraw.secret` from config.yml, or one kept in note-secret.txt.
fn secret() -> Vec<u8> {
    let (configured, folder) = with(|s| (s.config.str("withdraw.secret", ""), s.folder.clone()));
    if let Ok(key) = B64.decode(configured.trim()) {
        if !key.is_empty() {
            return key;
        }
    }
    let file = format!("{folder}/note-secret.txt");
    if let Some(key) = std::fs::read_to_string(&file).ok().and_then(|t| B64.decode(t.trim()).ok()).filter(|k| !k.is_empty()) {
        return key;
    }
    let mut key = vec![0u8; 32];
    let _ = getrandom::fill(&mut key);
    if std::fs::write(&file, B64.encode(&key)).is_err() {
        core::warn("Could not save note-secret.txt. Notes made now stop working after a restart.");
    }
    key
}

fn mac(currency: &str, value: i32) -> Hmac<Sha256> {
    signer(&secret(), currency, value)
}

fn signer(key: &[u8], currency: &str, value: i32) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length");
    mac.update(format!("{currency}:{value}").as_bytes());
    mac
}

fn tag(it: &ItemStack, key: &str) -> Option<NbtTag> {
    let tree: NbtTree = it.get_custom_data(NS, key)?;
    tree.tags.into_iter().nth(tree.root as usize)
}

fn read(it: &ItemStack) -> Read {
    if !it.has_custom_data(NS, MARKER) {
        return Read::NotANote;
    }
    let (Some(NbtTag::Int(value)), Some(NbtTag::StringTag(currency)), Some(NbtTag::StringTag(signature))) = (tag(it, VALUE), tag(it, CURRENCY), tag(it, SIGNATURE)) else {
        return Read::Invalid;
    };
    let created = match tag(it, CREATED) {
        Some(NbtTag::Long(t)) => t,
        _ => 0,
    };
    let genuine = value > 0 && B64.decode(&signature).is_ok_and(|sig| mac(&currency, value).verify_slice(&sig).is_ok());
    if genuine { Read::Note(Note { value, currency, created }) } else { Read::Invalid }
}

fn expired(note: &Note) -> bool {
    let days = with(|s| s.config.i64("withdraw.expiry-days", 0));
    days > 0 && now_millis() > note.created.saturating_add(days.saturating_mul(DAY_MS))
}

/// "dd-MM-yyyy" for a time in milliseconds, in UTC.
fn date(ms: i64) -> String {
    // Howard Hinnant's days to civil date.
    let z = ms.div_euclid(DAY_MS) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{day:02}-{month:02}-{year}")
}

fn make(value: i32) -> ItemStack {
    let now = now_millis();
    let (name, lore) = with(|s| {
        let money = s.format(f64::from(value));
        let fill = |line: &str| s.brand(line).replace("{money}", &money).replace("{date}", &date(now));
        (fill(&s.messages.str("withdraw.note-name", "<yellow>Money Satchel")), s.messages.list("withdraw.note-lore").iter().map(|l| fill(l)).collect::<Vec<_>>())
    });
    let it = items::make("player_head", 1);
    it.set_custom_name(Some(text::item(&name)));
    it.set_lore(lore.iter().map(|l| text::item(l)).collect::<Vec<_>>());
    let signature = B64.encode(mac(COINS, value).finalize().into_bytes());
    it.set_custom_data(NS, MARKER, &NbtTree { root: 0, tags: vec![NbtTag::Byte(1)] });
    it.set_custom_data(NS, VALUE, &NbtTree { root: 0, tags: vec![NbtTag::Int(value)] });
    it.set_custom_data(NS, CURRENCY, &NbtTree { root: 0, tags: vec![NbtTag::StringTag(COINS.into())] });
    it.set_custom_data(NS, SIGNATURE, &NbtTree { root: 0, tags: vec![NbtTag::StringTag(signature)] });
    it.set_custom_data(NS, CREATED, &NbtTree { root: 0, tags: vec![NbtTag::Long(now)] });
    it
}

/// One line per change in transactions.log, like SmartWithdraw wrote.
fn log(kind: &str, p: &Player, amount: i64) {
    use std::io::Write;
    let folder = with(|s| s.folder.clone());
    let line = format!("[{} UTC] {kind} | {} | {COINS} | {amount}\n", date(now_millis()), p.get_name());
    let file = std::fs::OpenOptions::new().create(true).append(true).open(format!("{folder}/transactions.log"));
    if let Ok(mut f) = file {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Usable here, or None after telling the player why not.
fn usable(p: &Player, it: &ItemStack) -> Option<Note> {
    match read(it) {
        Read::NotANote => None,
        Read::Invalid => {
            send(p, "withdraw.invalid", &[]);
            None
        }
        Read::Note(note) if note.currency != COINS => {
            send(p, "withdraw.other-currency", &[("currency", &note.currency)]);
            None
        }
        Read::Note(note) if expired(&note) => {
            send(p, "withdraw.expired", &[]);
            None
        }
        Read::Note(note) => Some(note),
    }
}

pub fn withdraw_cmd(sender: &dyn Tell, args: &[String]) {
    if !core::module("withdraw") || !core::module("economy") {
        return send(sender, "general.module-disabled", &[("module", "withdraw")]);
    }
    let Some(p) = sender.player() else { return send(sender, "general.players-only", &[]) };
    let Some(arg) = args.first() else { return send(&p, "withdraw.usage", &[]) };
    let value = with(|s| s.parse_amount(arg)).filter(|v| v.fract() == 0.0 && *v >= 1.0 && *v <= f64::from(i32::MAX));
    let Some(value) = value.map(|v| v as i32) else { return send(&p, "withdraw.bad-amount", &[("max", &i32::MAX.to_string())]) };
    let id = uuid_of(&p);
    let now = now_millis();
    let cooldown = with(|s| s.config.i64("withdraw.cooldown-seconds", 5)).max(0) * 1000;
    let last = LAST_WITHDRAW.with(|m| m.borrow().get(&id).copied()).unwrap_or(i64::MIN / 2);
    if now - last < cooldown {
        return send(&p, "withdraw.cooldown", &[("seconds", &((cooldown - (now - last) + 999) / 1000).to_string())]);
    }
    if !items::has_free_slot(&p) {
        return send(&p, "withdraw.inventory-full", &[]);
    }
    let paid = with(|s| if s.withdraw(&id, f64::from(value)) { Ok(()) } else { Err(s.format(s.balance(&id))) });
    if let Err(balance) = paid {
        return send(&p, "withdraw.not-enough", &[("balance", &balance)]);
    }
    let note = make(value);
    if items::give(&p, &note, 1) > 0 {
        with(|s| s.deposit(&id, f64::from(value)));
        return send(&p, "withdraw.inventory-full", &[]);
    }
    LAST_WITHDRAW.with(|m| m.borrow_mut().insert(id, now));
    log("WITHDRAW", &p, i64::from(value));
    send(&p, "withdraw.withdrawn", &[("money", &with(|s| s.format(f64::from(value))))]);
}

/// Deposits every valid note the player carries.
pub fn deposit_cmd(sender: &dyn Tell, _args: &[String]) {
    if !core::module("withdraw") || !core::module("economy") {
        return send(sender, "general.module-disabled", &[("module", "withdraw")]);
    }
    let Some(p) = sender.player() else { return send(sender, "general.players-only", &[]) };
    let inv = p.get_inventory().as_inventory();
    let mut slots = Vec::new();
    let mut total = 0i64;
    for slot in 0..inv.get_size() {
        let Some(it) = inv.get_item(slot) else { continue };
        if let Read::Note(note) = read(&it) {
            if note.currency == COINS && !expired(&note) {
                total += i64::from(note.value) * i64::from(it.get_count());
                slots.push(slot);
            }
        }
    }
    if slots.is_empty() {
        return send(&p, "withdraw.nothing-to-deposit", &[]);
    }
    let id = uuid_of(&p);
    if !with(|s| s.deposit(&id, total as f64)) {
        return send(&p, "withdraw.balance-full", &[]);
    }
    for slot in slots {
        inv.set_item(slot, None);
    }
    log("DEPOSIT", &p, total);
    send(&p, "withdraw.deposited", &[("money", &with(|s| s.format(total as f64)))]);
}

/// Right click redeems the note in hand, sneaking redeems the whole stack. Sneak and left
/// click splits it. True when the click was about a note, so nothing else happens with it.
pub fn on_interact(p: &Player, action: InteractAction) -> bool {
    let Some(it) = p.get_item_in_hand(Hand::Right) else { return false };
    if !it.has_custom_data(NS, MARKER) || !core::module("withdraw") {
        return false;
    }
    let sneaking = p.as_entity().is_sneaking();
    let right = matches!(action, InteractAction::RightClickAir | InteractAction::RightClickBlock);
    if !right && !sneaking {
        return false;
    }
    let id = uuid_of(p);
    let now = now_millis();
    let repeat = LAST_CLICK.with(|m| m.borrow_mut().insert(id.clone(), now)).is_some_and(|t| now - t < CLICK_WINDOW_MS);
    if repeat {
        return true;
    }
    let Some(note) = usable(p, &it) else { return true };
    if right { redeem(p, it, &note, sneaking) } else { split(p, it, &note) }
    true
}

fn redeem(p: &Player, it: ItemStack, note: &Note, whole_stack: bool) {
    let count = u32::from(it.get_count());
    let n = if whole_stack { count } else { 1 };
    let amount = i64::from(note.value) * i64::from(n);
    let id = uuid_of(p);
    if !with(|s| s.deposit(&id, amount as f64)) {
        return send(p, "withdraw.balance-full", &[]);
    }
    if n >= count {
        p.set_item_in_hand(Hand::Right, None);
    } else {
        it.set_count((count - n) as u8);
        p.set_item_in_hand(Hand::Right, Some(it));
    }
    log("DEPOSIT", p, amount);
    send(p, "withdraw.deposited", &[("money", &with(|s| s.format(amount as f64)))]);
}

/// Smaller notes for one note, largest denominations first. Empty when it can't be split.
fn split_values(value: i32, denominations: &[i32]) -> Vec<i32> {
    let mut smaller: Vec<i32> = denominations.iter().copied().filter(|d| *d > 0 && *d < value).collect();
    if smaller.is_empty() {
        return Vec::new();
    }
    smaller.sort_unstable_by(|a, b| b.cmp(a));
    let mut out = Vec::new();
    let mut left = value;
    for d in smaller {
        while left >= d {
            out.push(d);
            left -= d;
        }
    }
    if left > 0 {
        out.push(left);
    }
    out
}

fn split(p: &Player, it: ItemStack, note: &Note) {
    let denominations: Vec<i32> = with(|s| s.config.list("withdraw.denominations")).iter().filter_map(|d| d.trim().parse().ok()).collect();
    let parts = split_values(note.value, &denominations);
    // A huge note would make thousands of items. Those stay whole.
    if parts.is_empty() || parts.len() > 36 * 64 {
        return send(p, "withdraw.cannot-split", &[]);
    }
    let count = it.get_count();
    if count > 1 {
        it.set_count(count - 1);
        p.set_item_in_hand(Hand::Right, Some(it));
    } else {
        p.set_item_in_hand(Hand::Right, None);
    }
    let mut lost = 0i64;
    for value in parts {
        if items::give(p, &make(value), 1) > 0 {
            lost += i64::from(value);
        }
    }
    // What did not fit goes to the balance instead of disappearing.
    if lost > 0 {
        let id = uuid_of(p);
        with(|s| s.deposit(&id, lost as f64));
    }
    send(p, "withdraw.split", &[("money", &with(|s| s.format(f64::from(note.value))))]);
}

#[cfg(test)]
mod tests {
    use super::{date, signer, split_values, B64};
    use base64::Engine;
    use hmac::Mac;

    #[test]
    fn signatures_match_smartwithdraw() {
        // Made with javax.crypto HmacSHA256, as SmartWithdraw signs, with the key 0, 1, .., 31.
        let key: Vec<u8> = (0..32).collect();
        let signature = B64.encode(signer(&key, "coins", 1000).finalize().into_bytes());
        assert_eq!(signature, "Pq48yXsG3juv277Ood5NS9AmlBzdQsq5DaGlkG2W/No=");
    }

    #[test]
    fn dates_are_written_like_smartwithdraw() {
        assert_eq!(date(0), "01-01-1970");
        assert_eq!(date(1_795_530_294_600), "24-11-2026");
        assert_eq!(date(951_782_400_000), "29-02-2000");
    }

    #[test]
    fn notes_split_into_the_largest_smaller_values() {
        let d = [1, 10, 50, 100, 500, 2000];
        assert_eq!(split_values(1000, &d), vec![500, 500]);
        assert_eq!(split_values(65, &d), vec![50, 10, 1, 1, 1, 1, 1]);
        assert!(split_values(1, &d).is_empty());
    }
}
