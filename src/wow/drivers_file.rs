//! Gives the Hitchhiker addon a list of Warlocks to ask for a summon on every layer. In game, Hitchhiker only knows
//! the players it has heard, and a chat channel stops at the edge of a layer; a whisper doesn't, but needs a name.
//! Wuber, another summoning addon, publishes those names: one list per realm type and faction that anyone can read.
//!
//! [`refresh`] reads which servers you play on from Hitchhiker's SavedVariables, downloads their lists and writes them
//! to a small addon folder of its own, `SideQuest_Drivers`, which WoW loads with Hitchhiker at login and `/reload`.
//! Nothing is sent: these are plain downloads, and no character of yours is added to any list.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use reqwest::Client;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::inbox_file::{interface_line, lua_escape};
use super::savedvars::{self, LuaKey, LuaValue};
use crate::config::atomic_write;

/// Where the public lists are.
pub const LISTS_URL: &str = "https://helper.wuber.io";
const TIMEOUT: Duration = Duration::from_secs(10);
const ADDON: &str = "Hitchhiker";
const ADDON_DIR_NAME: &str = "SideQuest_Drivers";
const TOC_FILE_NAME: &str = "SideQuest_Drivers.toc";
const LUA_FILE_NAME: &str = "Drivers.lua";
const FACTIONS: [&str; 2] = ["A", "H"];
/// The longest name the game allows is well under this.
const MAX_NAME_CHARS: usize = 40;

/// Driver name to when they were last seen driving (Unix seconds).
type Drivers = BTreeMap<String, i64>;
/// Game server number to faction (`A` or `H`) to its drivers.
type Servers = BTreeMap<i64, BTreeMap<&'static str, Drivers>>;

/// `GET /v1/servers`: which realm type each game server is, by its number.
#[derive(Deserialize)]
struct ServersDto {
    servers: HashMap<String, String>,
}

/// `GET /v1/list/{realm type}/{faction}.json`: name, role (`d` for a driver), last seen driving, place.
#[derive(Deserialize)]
struct ListDto {
    names: Vec<(String, String, i64, i64)>,
}

/// Downloads the lists for the servers played on in `flavor_dir` and writes them for Hitchhiker. Does nothing
/// without Hitchhiker. A failed download leaves the lists already there alone.
pub async fn refresh(client: &Client, base: &str, flavor_dir: &Path) -> Result<()> {
    if !flavor_dir.join("Interface/AddOns").join(ADDON).is_dir() {
        return Ok(());
    }
    let mut servers = Servers::new();
    let played = played_servers(flavor_dir);
    if !played.is_empty() {
        let realms: ServersDto = get(client, format!("{base}/v1/servers")).await?;
        let mut lists: HashMap<&str, BTreeMap<&'static str, Drivers>> = HashMap::new();
        for id in played {
            let Some(realm) = realms.servers.get(&id.to_string()).filter(|r| is_realm_type(r))
            else {
                continue;
            };
            if !lists.contains_key(realm.as_str()) {
                let mut sides = BTreeMap::new();
                for faction in FACTIONS {
                    let list: ListDto =
                        get(client, format!("{base}/v1/list/{realm}/{faction}.json")).await?;
                    sides.insert(faction, drivers(list));
                }
                lists.insert(realm, sides);
            }
            if let Some(sides) = lists.get(realm.as_str()) {
                servers.insert(id, sides.clone());
            }
        }
    }
    write(flavor_dir, &servers, Utc::now().timestamp())
}

async fn get<T: DeserializeOwned>(client: &Client, url: String) -> Result<T> {
    let response = client
        .get(&url)
        .timeout(TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("downloading {url}"))?;
    let bytes = response.bytes().await.with_context(|| format!("downloading {url}"))?;
    serde_json::from_slice(&bytes).with_context(|| format!("reading {url}"))
}

/// The game servers any account here has played on with Hitchhiker (`HitchhikerDB.servers`, keyed by number).
fn played_servers(flavor_dir: &Path) -> BTreeSet<i64> {
    let Ok(accounts) = std::fs::read_dir(flavor_dir.join("WTF/Account")) else {
        return BTreeSet::new();
    };
    accounts
        .flatten()
        .filter_map(|account| {
            savedvars::read_text(&account.path().join("SavedVariables/Hitchhiker.lua")).ok()
        })
        .filter_map(|text| savedvars::parse_document(&text).ok())
        .flat_map(|doc| match doc.get("HitchhikerDB").and_then(|db| db.get("servers")) {
            Some(LuaValue::Table(entries)) => entries
                .iter()
                .filter_map(|(key, _)| match key {
                    LuaKey::Index(id) => Some(*id),
                    LuaKey::Str(_) => None,
                })
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// `US-PvE` and the like: it becomes part of a URL.
fn is_realm_type(realm: &str) -> bool {
    !realm.is_empty()
        && realm.len() <= 16
        && realm.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn drivers(list: ListDto) -> Drivers {
    list.names
        .into_iter()
        .filter(|(_, role, seen, _)| role == "d" && *seen > 0)
        .filter_map(|(name, _, seen, _)| Some((as_written_in_game(&name)?, seen)))
        .collect()
}

/// The list has names in lower case; the game capitalises both words. `None` for anything but a first and last name.
fn as_written_in_game(name: &str) -> Option<String> {
    let words: Vec<&str> = name.split(' ').collect();
    let well_formed = words.len() == 2
        && name.chars().count() <= MAX_NAME_CHARS
        && words.iter().all(|word| {
            word.starts_with(char::is_alphabetic)
                && word.chars().all(|c| c.is_alphabetic() || c == '\'' || c == '-')
        });
    well_formed.then(|| {
        words
            .iter()
            .map(|word| {
                let mut chars = word.chars();
                chars.next().into_iter().flat_map(char::to_uppercase).chain(chars).collect()
            })
            .collect::<Vec<String>>()
            .join(" ")
    })
}

fn write(flavor_dir: &Path, servers: &Servers, made: i64) -> Result<()> {
    let dir = flavor_dir.join("Interface/AddOns").join(ADDON_DIR_NAME);
    // The .lua first: WoW won't load an addon whose .toc lists a missing file.
    atomic_write(&dir.join(LUA_FILE_NAME), render_lua(servers, made).as_bytes())
        .context("writing Drivers.lua")?;
    let toc_path = dir.join(TOC_FILE_NAME);
    let toc = render_toc(&interface_line(flavor_dir, ADDON));
    if std::fs::read(&toc_path).ok().is_none_or(|existing| existing != toc.as_bytes()) {
        atomic_write(&toc_path, toc.as_bytes()).context("writing SideQuest_Drivers.toc")?;
    }
    Ok(())
}

fn render_toc(interface: &str) -> String {
    format!(
        "## Interface: {interface}\n\
         ## Dependencies: {ADDON}\n\
         ## Title: SideQuest Drivers\n\
         ## Notes: Warlocks for Hitchhiker to ask, kept current by SideQuest Companion.\n\
         ## Author: SideQuest Companion\n\
         ## Version: 1\n\
         {LUA_FILE_NAME}\n"
    )
}

fn render_lua(servers: &Servers, made: i64) -> String {
    let mut out = format!(
        "-- Written by SideQuest Companion; replaced every 15 minutes. Don't edit.\n\
         SideQuestDrivers = {{\n\
         \x20   v = 1,\n\
         \x20   made = {made},\n\
         \x20   servers = {{\n"
    );
    for (id, sides) in servers {
        let _ = writeln!(out, "        [{id}] = {{");
        for (faction, drivers) in sides {
            let _ = writeln!(out, "            {faction} = {{");
            for (name, seen) in drivers {
                let _ = writeln!(out, "                [\"{}\"] = {seen},", lua_escape(name));
            }
            out.push_str("            },\n");
        }
        out.push_str("        },\n");
    }
    out.push_str("    },\n}\n");
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use pretty_assertions::assert_eq;
    use tempfile::{TempDir, tempdir};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn flavor_with_hitchhiker(saved: &str) -> TempDir {
        let dir = tempdir().unwrap();
        let addon = dir.path().join("Interface/AddOns/Hitchhiker");
        std::fs::create_dir_all(&addon).unwrap();
        std::fs::write(addon.join("Hitchhiker.toc"), "## Interface: 16009\n").unwrap();
        let saved_dir = dir.path().join("WTF/Account/1#1/SavedVariables");
        std::fs::create_dir_all(&saved_dir).unwrap();
        std::fs::write(saved_dir.join("Hitchhiker.lua"), saved).unwrap();
        dir
    }

    fn lua_path(flavor: &TempDir) -> PathBuf {
        flavor.path().join("Interface/AddOns/SideQuest_Drivers/Drivers.lua")
    }

    async fn answer(server: &MockServer, at: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn writes_the_lists_of_the_servers_played_on() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/v1/servers",
            serde_json::json!({"v": 1, "servers": {"6929": "US-PvE", "6922": "US-PvP", "7": "../x"}}),
        )
        .await;
        answer(
            &server,
            "/v1/list/US-PvE/A.json",
            serde_json::json!({"v": 1, "names": [
                ["lyra lock", "d", 1798158100, 0],
                ["élan o'dell", "d", 1798158200, 3],
                ["never seen", "d", 0, 0],
                ["some rider", "r", 1798158100, 0],
                ["bad\"] = 1, os.exit()", "d", 1798158100, 0],
                ["single", "d", 1798158100, 0]
            ]}),
        )
        .await;
        answer(&server, "/v1/list/US-PvE/H.json", serde_json::json!({"names": []})).await;

        let flavor = flavor_with_hitchhiker(
            "HitchhikerDB = {\n[\"servers\"] = {\n[6929] = true,\n[7] = true,\n[99] = true,\n},\n}\n",
        );
        let client = crate::api::client().unwrap();
        refresh(&client, &server.uri(), flavor.path()).await.unwrap();

        let lua = std::fs::read_to_string(lua_path(&flavor)).unwrap();
        let doc = savedvars::parse_document(&lua).unwrap();
        let LuaValue::Table(servers) = doc["SideQuestDrivers"].get("servers").unwrap() else {
            panic!("servers is a table");
        };
        assert_eq!(servers.len(), 1, "only a known server with a sane realm type");
        assert_eq!(servers[0].0, LuaKey::Index(6929));
        assert_eq!(
            servers[0].1.get("A").unwrap(),
            &LuaValue::Table(vec![
                (LuaKey::Str("Lyra Lock".to_owned()), LuaValue::Number(1_798_158_100.0)),
                (LuaKey::Str("Élan O'dell".to_owned()), LuaValue::Number(1_798_158_200.0)),
            ])
        );
        let toc = std::fs::read_to_string(lua_path(&flavor).with_file_name(TOC_FILE_NAME)).unwrap();
        assert!(toc.starts_with("## Interface: 16009\n## Dependencies: Hitchhiker\n"), "{toc}");

        // The service goes away: what's there stays.
        server.reset().await;
        assert!(refresh(&client, &server.uri(), flavor.path()).await.is_err());
        assert_eq!(std::fs::read_to_string(lua_path(&flavor)).unwrap(), lua);
    }

    #[tokio::test]
    async fn leaves_an_empty_list_until_hitchhiker_names_a_server_and_nothing_without_it() {
        let client = crate::api::client().unwrap();
        let nowhere = "http://127.0.0.1:9";

        let flavor = flavor_with_hitchhiker("HitchhikerDB = {\n}\n");
        refresh(&client, nowhere, flavor.path()).await.unwrap();
        let lua = std::fs::read_to_string(lua_path(&flavor)).unwrap();
        assert!(savedvars::parse_document(&lua).unwrap().contains_key("SideQuestDrivers"));

        let without = tempdir().unwrap();
        std::fs::create_dir_all(without.path().join("Interface/AddOns")).unwrap();
        refresh(&client, nowhere, without.path()).await.unwrap();
        assert!(!lua_path(&without).exists());
    }
}
