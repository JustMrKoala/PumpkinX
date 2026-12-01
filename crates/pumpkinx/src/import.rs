//! Imports the folder of a vanilla, Spigot, Paper or Purpur server on the first start.
//!
//! Before `pumpkin.toml` exists, the settings in `server.properties` are carried over, the world
//! keeps its Anvil region files, and the player lists and Keystone data are copied to where
//! `PumpkinX` reads them. Nothing from the old server is changed or removed, so it can still be
//! started from the same folder.

use std::{
    fs,
    path::{Path, PathBuf},
};

use pumpkin_config::PumpkinConfig;
use toml::{Table, Value};

/// Player lists that vanilla keeps next to `server.properties` and Pumpkin keeps in `data/`.
const PLAYER_LISTS: [&str; 4] = [
    "ops.json",
    "whitelist.json",
    "banned-players.json",
    "banned-ips.json",
];

/// Keystone files that the Pumpkin build reads as the Bukkit build wrote them.
const KEYSTONE_FILES: [&str; 9] = [
    "config.yml",
    "messages.yml",
    "roles.yml",
    "shop.yml",
    "sidebar.yml",
    "players.yml",
    "skins-cache.yml",
    "orders.yml",
    "auctions.yml",
];

/// What the import did. It runs before the logger exists, so it is logged afterwards.
#[derive(Default)]
pub struct ImportReport {
    notes: Vec<String>,
    warnings: Vec<String>,
}

impl ImportReport {
    pub fn log(&self) {
        for note in &self.notes {
            tracing::info!("{note}");
        }
        for warning in &self.warnings {
            tracing::warn!("{warning}");
        }
    }
}

/// Imports a vanilla style server folder, once, before the configuration is loaded.
#[must_use]
pub fn import_vanilla_server(dir: &Path) -> ImportReport {
    let mut report = ImportReport::default();
    let properties_path = dir.join("server.properties");
    if dir.join("pumpkin.toml").exists() || !properties_path.exists() {
        return report;
    }
    let properties = match fs::read_to_string(&properties_path) {
        Ok(text) => parse_properties(&text),
        Err(err) => {
            report.warnings.push(format!(
                "Couldn't read server.properties, not importing it: {err}"
            ));
            return report;
        }
    };

    let Ok(Value::Table(mut config)) = Value::try_from(PumpkinConfig::default()) else {
        report.warnings.push(
            "Couldn't build the default pumpkin.toml, not importing server.properties".to_string(),
        );
        return report;
    };
    apply_properties(&mut config, &properties);
    let world = properties
        .iter()
        .find(|(key, _)| key == "level-name")
        .map_or("world", |(_, value)| value.as_str());
    if has_anvil_regions(&dir.join(world)) {
        // Pumpkin converts other formats in place at startup. Keeping Anvil leaves the world
        // readable by the old server, so going back stays possible.
        set(
            &mut config,
            &["world", "chunk", "type"],
            Value::from("anvil"),
        );
    }
    if dir.join("server-icon.png").is_file() {
        set(
            &mut config,
            &["favicon_path"],
            Value::from("server-icon.png"),
        );
    }
    apply_floodgate(&mut config, &dir.join("plugins/floodgate/config.yml"));

    let written = toml::to_string(&config)
        .map_err(|err| err.to_string())
        .and_then(|text| fs::write(dir.join("pumpkin.toml"), text).map_err(|err| err.to_string()));
    if let Err(err) = written {
        report
            .warnings
            .push(format!("Couldn't write the imported pumpkin.toml: {err}"));
        return report;
    }
    report
        .notes
        .push("Imported server.properties into pumpkin.toml".to_string());

    copy_missing(dir, &dir.join("data"), &PLAYER_LISTS, &mut report);
    copy_missing(
        &dir.join("plugins/Keystone"),
        &dir.join("plugins/data/Keystone"),
        &KEYSTONE_FILES,
        &mut report,
    );
    copy_note_secret(dir, &mut report);
    if !dir.join("pumpkinx.toml").exists() {
        write_pumpkinx_settings(dir, &mut report);
    }
    report
}

/// Keystone's notes use the format of `SmartWithdraw`. With its signing key, notes players still
/// hold keep their value.
fn copy_note_secret(dir: &Path, report: &mut ImportReport) {
    let target = dir.join("plugins/data/Keystone/note-secret.txt");
    let Ok(text) = fs::read_to_string(dir.join("plugins/SmartWithdraw/config.yml")) else {
        return;
    };
    if target.exists() {
        return;
    }
    let Some(secret) = smartwithdraw_secret(&text) else {
        return;
    };
    match target
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(&target, secret))
    {
        Ok(()) => report
            .notes
            .push("SmartWithdraw notes stay valid with Keystone's /withdraw".to_string()),
        Err(err) => report.warnings.push(format!(
            "Couldn't copy the SmartWithdraw signing key: {err}"
        )),
    }
}

/// `security.secret` from the `SmartWithdraw` config.
fn smartwithdraw_secret(config: &str) -> Option<String> {
    let mut in_security = false;
    config
        .lines()
        .find_map(|line| {
            if !line.starts_with(' ') && !line.trim().is_empty() {
                in_security = line.trim_end() == "security:";
                return None;
            }
            let (key, value) = line.trim().split_once(':')?;
            (in_security && key == "secret")
                .then(|| value.trim().trim_matches(['"', '\'']).to_string())
        })
        .filter(|secret| !secret.is_empty())
}

/// Turns on the `PumpkinX` features that replace plugins the server had.
fn write_pumpkinx_settings(dir: &Path, report: &mut ImportReport) {
    let mut settings = Table::new();
    if has_plugin(dir, "orebfuscator") {
        // Server culling does what Orebfuscator did: hide ores and caves from x-ray.
        set(&mut settings, &["culling", "enabled"], Value::Boolean(true));
        report
            .notes
            .push("Orebfuscator was installed, so server culling is on".to_string());
    }
    if has_plugin(dir, "instarestock")
        && let Some((unlimited, price_penalty)) =
            instarestock_settings(&dir.join("plugins/InstaRestock/config.json"))
    {
        set(
            &mut settings,
            &["trades", "unlimited"],
            Value::Boolean(unlimited),
        );
        set(
            &mut settings,
            &["trades", "price_penalty"],
            Value::Boolean(price_penalty),
        );
        report
            .notes
            .push("Took the villager trade settings over from InstaRestock".to_string());
    }
    if settings.is_empty() {
        return;
    }
    let written = toml::to_string(&settings)
        .map_err(|err| err.to_string())
        .and_then(|text| fs::write(dir.join("pumpkinx.toml"), text).map_err(|err| err.to_string()));
    if let Err(err) = written {
        report
            .warnings
            .push(format!("Couldn't write pumpkinx.toml: {err}"));
    }
}

/// `(unlimited, price_penalty)` from the `config.json` of `InstaRestock`. A limited number of trades
/// per restock has no counterpart, so only its unlimited mode carries over.
fn instarestock_settings(path: &Path) -> Option<(bool, bool)> {
    let json: serde_json::Value = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    if json["uninstallMode"].as_bool() == Some(true) {
        return None;
    }
    let max_trades = json["maxTrades"].as_i64().unwrap_or(i64::from(i32::MAX));
    let unlimited = max_trades <= 0 || max_trades == i64::from(i32::MAX);
    let price_penalty = !json["disablePricePenalty"].as_bool().unwrap_or(true);
    Some((unlimited, price_penalty))
}

/// Reads a Java `.properties` file: `key=value` lines with backslash escapes.
fn parse_properties(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim_start)
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with('!'))
        .filter_map(|line| {
            let split = line.find(['=', ':']).filter(|&i| !is_escaped(line, i))?;
            Some((
                unescape(line[..split].trim()),
                unescape(line[split + 1..].trim_start()),
            ))
        })
        .collect()
}

fn is_escaped(line: &str, index: usize) -> bool {
    line[..index]
        .bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count()
        % 2
        == 1
}

fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if let Some(c) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(c);
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

fn apply_properties(config: &mut Table, properties: &[(String, String)]) {
    let mut port = None;
    let mut ip = None;
    for (key, value) in properties {
        match key.as_str() {
            "server-port" => port = value.parse::<u16>().ok(),
            "server-ip" => ip = Some(value.clone()).filter(|ip| !ip.is_empty()),
            _ => {
                for (path, value) in setting(key, value) {
                    set(config, path, value);
                }
            }
        }
    }
    if let Some(port) = port {
        let ip = ip.unwrap_or_else(|| "0.0.0.0".to_string());
        set(
            config,
            &["networking", "java", "address"],
            Value::from(format!("{ip}:{port}")),
        );
    }
}

/// Where one `server.properties` value goes in `pumpkin.toml`.
fn setting(key: &str, value: &str) -> Vec<(&'static [&'static str], Value)> {
    let flag = Value::from(value == "true");
    let number = value.parse::<i64>().ok();
    let one = |path: &'static [&'static str], value: Option<Value>| {
        value.map(|value| vec![(path, value)]).unwrap_or_default()
    };
    // Pumpkin accepts 2 to 64 chunks, vanilla allows 2 to 32.
    let distance = number.map(|n| Value::from(n.clamp(2, 64)));
    let both_editions =
        |java: &'static [&'static str], bedrock: &'static [&'static str], value: Option<Value>| {
            value
                .map(|value| vec![(java, value.clone()), (bedrock, value)])
                .unwrap_or_default()
        };
    match key {
        "level-seed" if !value.is_empty() => one(&["seed"], Some(Value::from(value))),
        "level-name" if !value.is_empty() => one(&["default_level_name"], Some(Value::from(value))),
        "difficulty" => one(&["default_difficulty"], difficulty(value).map(Value::from)),
        "gamemode" => one(&["default_gamemode"], gamemode(value).map(Value::from)),
        "force-gamemode" => one(&["force_gamemode"], Some(flag)),
        "hardcore" => one(&["hardcore"], Some(flag)),
        "allow-nether" => one(&["allow_nether"], Some(flag)),
        "white-list" => one(&["white_list"], Some(flag)),
        "enforce-whitelist" => one(&["enforce_whitelist"], Some(flag)),
        "accepts-transfers" => one(&["accepts_transfers"], Some(flag)),
        "spawn-protection" => one(&["spawn_protection"], number.map(|n| Value::from(n.max(0)))),
        "op-permission-level" => one(
            &["op_permission_level"],
            number.map(|n| Value::from(n.clamp(0, 4))),
        ),
        "pvp" => one(&["pvp", "enabled"], Some(flag)),
        "online-mode" => one(&["networking", "java", "online_mode"], Some(flag)),
        "prevent-proxy-connections" => one(
            &[
                "networking",
                "java",
                "authentication",
                "prevent_proxy_connections",
            ],
            Some(flag),
        ),
        "network-compression-threshold" => match number {
            Some(threshold) if threshold < 0 => one(
                &["networking", "java", "compression", "enabled"],
                Some(Value::from(false)),
            ),
            threshold => one(
                &["networking", "java", "compression", "threshold"],
                threshold.map(Value::from),
            ),
        },
        "motd" => both_editions(
            &["networking", "java", "motd"],
            &["networking", "bedrock", "motd"],
            Some(Value::from(value)),
        ),
        "max-players" => both_editions(
            &["networking", "java", "max_players"],
            &["networking", "bedrock", "max_players"],
            number.map(|n| Value::from(n.max(0))),
        ),
        "view-distance" => both_editions(
            &["networking", "java", "view_distance"],
            &["networking", "bedrock", "view_distance"],
            distance,
        ),
        "simulation-distance" => both_editions(
            &["networking", "java", "simulation_distance"],
            &["networking", "bedrock", "simulation_distance"],
            distance,
        ),
        _ => Vec::new(),
    }
}

/// Bedrock players who joined through Geyser keep their UUID and name.
fn apply_floodgate(config: &mut Table, path: &Path) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    set(
        config,
        &["networking", "bedrock", "floodgate_uuids"],
        Value::from(true),
    );
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim_matches('\'');
        match key {
            "username-prefix" => {
                set(
                    config,
                    &["networking", "bedrock", "username_prefix"],
                    Value::from(value),
                );
            }
            "replace-spaces" => set(
                config,
                &["networking", "bedrock", "replace_username_spaces"],
                Value::from(value == "true"),
            ),
            _ => {}
        }
    }
}

fn difficulty(value: &str) -> Option<&'static str> {
    Some(match value {
        "peaceful" | "0" => "Peaceful",
        "easy" | "1" => "Easy",
        "normal" | "2" => "Normal",
        "hard" | "3" => "Hard",
        _ => return None,
    })
}

fn gamemode(value: &str) -> Option<&'static str> {
    Some(match value {
        "survival" | "0" => "Survival",
        "creative" | "1" => "Creative",
        "adventure" | "2" => "Adventure",
        "spectator" | "3" => "Spectator",
        _ => return None,
    })
}

/// Sets a value at a path of nested tables, creating the tables on the way.
fn set(config: &mut Table, path: &[&str], value: Value) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut table = config;
    for key in parents {
        let entry = table
            .entry((*key).to_string())
            .or_insert_with(|| Value::Table(Table::new()));
        let Value::Table(inner) = entry else {
            return;
        };
        table = inner;
    }
    table.insert((*last).to_string(), value);
}

fn has_anvil_regions(world: &Path) -> bool {
    let overworld = [
        world.join("dimensions/minecraft/overworld/region"),
        world.join("region"),
    ];
    overworld.iter().any(|folder| {
        fs::read_dir(folder).is_ok_and(|mut entries| {
            entries.any(|entry| {
                entry.is_ok_and(|entry| entry.path().extension().is_some_and(|ext| ext == "mca"))
            })
        })
    })
}

/// Whether an enabled plugin jar whose name contains `name` is in `plugins/`.
fn has_plugin(dir: &Path, name: &str) -> bool {
    fs::read_dir(dir.join("plugins")).is_ok_and(|mut entries| {
        entries.any(|entry| {
            entry.is_ok_and(|entry| {
                let file = entry.file_name().to_string_lossy().to_lowercase();
                Path::new(&file)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
                    && file.contains(name)
            })
        })
    })
}

/// Copies files that exist in `from` and not yet in `to`.
fn copy_missing(from: &Path, to: &Path, files: &[&str], report: &mut ImportReport) {
    let missing: Vec<(PathBuf, PathBuf)> = files
        .iter()
        .map(|file| (from.join(file), to.join(file)))
        .filter(|(source, target)| source.is_file() && !target.exists())
        .collect();
    if missing.is_empty() {
        return;
    }
    if let Err(err) = fs::create_dir_all(to) {
        report
            .warnings
            .push(format!("Couldn't create {}: {err}", to.display()));
        return;
    }
    for (source, target) in missing {
        match fs::copy(&source, &target) {
            Ok(_) => report.notes.push(format!("Imported {}", target.display())),
            Err(err) => report
                .warnings
                .push(format!("Couldn't import {}: {err}", source.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_escaped_properties() {
        let properties = parse_properties(
            "#Minecraft server properties\nmotd=\\u00A7aHello\\!\nlevel-type=minecraft\\:normal\nlevel-seed=\n",
        );
        assert_eq!(
            properties,
            vec![
                ("motd".to_string(), "\u{a7}aHello!".to_string()),
                ("level-type".to_string(), "minecraft:normal".to_string()),
                ("level-seed".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn finds_the_smartwithdraw_secret() {
        let config = "branding:
  secret: no
# key
security:
  secret: 'abc+/='
update:
  enabled: true
";
        assert_eq!(smartwithdraw_secret(config).as_deref(), Some("abc+/="));
        assert_eq!(
            smartwithdraw_secret(
                "security:
  secret: ''
"
            ),
            None
        );
    }

    #[test]
    fn maps_properties_onto_the_default_config() -> Result<(), Box<dyn std::error::Error>> {
        let Value::Table(mut config) = Value::try_from(PumpkinConfig::default())? else {
            return Err("the default config is not a table".into());
        };
        apply_properties(
            &mut config,
            &parse_properties(
                "server-port=25570\nonline-mode=false\nview-distance=6\ndifficulty=hard\nspawn-protection=0\n",
            ),
        );
        let parsed: PumpkinConfig = toml::from_str(&toml::to_string(&config)?)?;
        let java = &parsed.advanced.networking.java;
        assert_eq!(java.address.port(), 25570);
        assert!(!java.online_mode);
        assert_eq!(java.view_distance.get(), 6);
        assert_eq!(parsed.advanced.networking.bedrock.view_distance.get(), 6);
        assert_eq!(parsed.basic.spawn_protection, 0);
        assert!(matches!(
            parsed.basic.default_difficulty,
            pumpkin_util::Difficulty::Hard
        ));
        Ok(())
    }
}
