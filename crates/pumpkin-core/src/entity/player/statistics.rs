use pumpkin_data::Block;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
pub use pumpkin_data::statistic::{CustomStatistic, StatisticCategory};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use rustc_hash::FxHashMap;

#[derive(Default)]
pub struct Statistics {
    /// (Category ID, Statistic ID) -> Value
    pub stats: FxHashMap<(i32, i32), i32>,
}

impl Statistics {
    pub fn increment(&mut self, category: StatisticCategory, stat: i32, amount: i32) {
        let entry = self.stats.entry((category as i32, stat)).or_insert(0);
        *entry = entry.saturating_add(amount);
    }

    pub fn increment_custom(&mut self, stat: CustomStatistic, amount: i32) {
        self.increment(StatisticCategory::Custom, stat as i32, amount);
    }

    pub fn set(&mut self, category: StatisticCategory, stat: i32, value: i32) {
        self.stats.insert((category as i32, stat), value);
    }

    #[must_use]
    pub fn get(&self, category: StatisticCategory, stat: i32) -> i32 {
        *self.stats.get(&(category as i32, stat)).unwrap_or(&0)
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        let mut stats_compound = NbtCompound::new();
        for ((category, stat), value) in &self.stats {
            stats_compound.put_int(&format!("{category}:{stat}"), *value);
        }
        nbt.put_compound("Statistics", stats_compound);
    }

    pub fn read_nbt(&mut self, nbt: &NbtCompound) {
        if let Some(stats_compound) = nbt.get_compound("Statistics") {
            for (key, tag) in &stats_compound.child_tags {
                let parts: Vec<&str> = key.split(':').collect();
                if let (NbtTag::Int(value), [cat_str, stat_str]) = (tag, parts.as_slice())
                    && let (Ok(category), Ok(stat)) =
                        (cat_str.parse::<i32>(), stat_str.parse::<i32>())
                {
                    self.stats.insert((category, stat), *value);
                }
            }
        }
    }
}

/// Reads vanilla's `stats/<uuid>.json`. Pumpkin keeps statistics in the player file instead.
/// Unknown categories and entries are skipped.
#[must_use]
pub fn from_vanilla_json(json: &serde_json::Value) -> Statistics {
    let mut stats = Statistics::default();
    let categories = json.get("stats").and_then(serde_json::Value::as_object);
    for (category_name, entries) in categories.into_iter().flatten() {
        let Some(category) = StatisticCategory::from_registry_key(category_name) else {
            continue;
        };
        for (name, value) in entries.as_object().into_iter().flatten() {
            let id = match category {
                StatisticCategory::Mined => {
                    Block::from_name(name).map(|block| i32::from(block.id.as_u16()))
                }
                StatisticCategory::Killed | StatisticCategory::KilledBy => {
                    EntityType::from_name(name).map(|entity| i32::from(entity.id))
                }
                StatisticCategory::Custom => {
                    CustomStatistic::from_registry_key(name).map(|stat| stat as i32)
                }
                _ => Item::from_registry_key(name).map(|item| i32::from(item.id)),
            };
            if let (Some(id), Some(value)) = (id, value.as_i64()) {
                stats.set(category, id, i32::try_from(value).unwrap_or(i32::MAX));
            }
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_vanilla_statistics() {
        let json = serde_json::json!({
            "stats": {
                "minecraft:mined": { "minecraft:dirt": 59 },
                "minecraft:killed": { "minecraft:zombie": 2 },
                "minecraft:used": { "minecraft:stone_axe": 7 },
                "minecraft:custom": { "minecraft:jump": 5, "minecraft:not_a_stat": 1 }
            },
            "DataVersion": 5023
        });
        let stats = from_vanilla_json(&json);
        assert_eq!(
            stats.get(StatisticCategory::Mined, i32::from(Block::DIRT.id.as_u16())),
            59
        );
        assert_eq!(
            stats.get(StatisticCategory::Killed, i32::from(EntityType::ZOMBIE.id)),
            2
        );
        assert_eq!(
            stats.get(StatisticCategory::Used, i32::from(Item::STONE_AXE.id)),
            7
        );
        assert_eq!(
            stats.get(StatisticCategory::Custom, CustomStatistic::Jump as i32),
            5
        );
        assert_eq!(stats.stats.len(), 4);
    }
}
