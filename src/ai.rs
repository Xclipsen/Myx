//! Headless natural-language Spotify account management (`myx ai ...`).
//!
//! OpenAI chooses from a deliberately small set of typed Spotify operations;
//! this module executes them locally with the user's OAuth token. Credentials
//! never enter the model context.

use std::io::{self, IsTerminal, Write};

use anyhow::{anyhow, bail, Context, Result};
use reqwest::blocking::{Client, Response};
use serde_json::{json, Value};

use crate::config;
use crate::util::urlencode;
use crate::webapi::WebApi;

const OPENAI_RESPONSES: &str = "https://api.openai.com/v1/responses";
const SPOTIFY_API: &str = "https://api.spotify.com/v1";
const MAX_AGENT_TURNS: usize = 10;

pub fn run_cli(args: &[String]) -> i32 {
    match run(args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("myx ai: {error:#}");
            1
        }
    }
}

fn run(args: &[String]) -> Result<()> {
    let assume_yes = args.iter().any(|arg| arg == "--yes" || arg == "-y");
    let prompt_parts: Vec<&str> = args
        .iter()
        .filter(|arg| *arg != "--yes" && *arg != "-y")
        .map(String::as_str)
        .collect();
    let prompt = prompt_parts.join(" ");
    if prompt.trim().is_empty() {
        println!("Usage: myx ai [--yes] <instruction>\n\nExample:\n  myx ai \"Create a private playlist called Night Drive with 15 synthwave tracks\"");
        return Ok(());
    }

    let api_key = std::env::var("OPENAI_API_KEY").map_err(|_| {
        anyhow!("OPENAI_API_KEY is not set (the key is read from the environment and never stored)")
    })?;
    let model =
        std::env::var("MYX_OPENAI_MODEL").unwrap_or_else(|_| config::get().openai_model.clone());
    let mut spotify = WebApi::init().context("Spotify authorization")?;
    let token = spotify.valid_token().context("refresh Spotify token")?;
    let mut agent = Agent::new(api_key, model, token, assume_yes)?;
    let answer = agent.execute(&prompt)?;
    println!("{answer}");
    Ok(())
}

struct Agent {
    openai: Client,
    spotify: Client,
    api_key: String,
    model: String,
    token: String,
    assume_yes: bool,
}

impl Agent {
    fn new(api_key: String, model: String, token: String, assume_yes: bool) -> Result<Self> {
        let openai = Client::builder()
            .timeout(std::time::Duration::from_secs(90))
            .build()?;
        let spotify = Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()?;
        Ok(Self {
            openai,
            spotify,
            api_key,
            model,
            token,
            assume_yes,
        })
    }

    fn execute(&mut self, prompt: &str) -> Result<String> {
        let mut input = vec![json!({"role": "user", "content": prompt})];
        for _ in 0..MAX_AGENT_TURNS {
            let response = self.openai
                .post(OPENAI_RESPONSES)
                .bearer_auth(&self.api_key)
                .json(&json!({
                    "model": self.model,
                    "store": false,
                    "include": ["reasoning.encrypted_content"],
                    "instructions": "You are the Spotify account manager inside the Myx terminal player. Carry out the user's request with the provided tools. Resolve names by listing or searching. Never invent Spotify IDs. Prefer private playlists unless the user explicitly asks for public. Explain briefly what changed. You cannot change billing, password, email, subscription, or other settings unavailable through the Spotify Web API; say so when asked. Answer in the user's language.",
                    "input": input,
                    "tools": tools(),
                    "tool_choice": "auto",
                    "parallel_tool_calls": false
                }))
                .send()
                .context("call OpenAI Responses API")?;
            let value = response_json(response, "OpenAI")?;
            let output = value["output"].as_array().cloned().unwrap_or_default();
            let calls: Vec<Value> = output
                .iter()
                .filter(|item| item["type"] == "function_call")
                .cloned()
                .collect();
            input.extend(output);
            if calls.is_empty() {
                return output_text(&value).ok_or_else(|| anyhow!("OpenAI returned no text"));
            }
            for call in calls {
                let call_id = call["call_id"].as_str().unwrap_or_default();
                let name = call["name"].as_str().unwrap_or_default();
                let arguments: Value =
                    serde_json::from_str(call["arguments"].as_str().unwrap_or("{}"))
                        .context("parse tool arguments")?;
                let result = match self.call_tool(name, &arguments) {
                    Ok(value) => value,
                    Err(error) => json!({"error": format!("{error:#}")}),
                };
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": result.to_string()
                }));
            }
        }
        bail!("agent stopped after {MAX_AGENT_TURNS} tool rounds")
    }

    fn call_tool(&mut self, name: &str, args: &Value) -> Result<Value> {
        match name {
            "get_profile" => self.get("/me"),
            "list_playlists" => self.list_playlists(),
            "get_playlist_items" => self.playlist_items(args),
            "search" => self.search(
                required(args, "query")?,
                optional_u64(args, "limit", 10).min(25),
            ),
            "create_playlist" => self.create_playlist(args),
            "update_playlist" => {
                if args["public"].as_bool() == Some(true) {
                    self.confirm("make a playlist public")?;
                }
                self.update_playlist(args)
            }
            "add_tracks_to_playlist" => self.add_tracks(args),
            "remove_tracks_from_playlist" => {
                self.confirm("remove tracks from a playlist")?;
                self.remove_tracks(args)
            }
            "save_to_library" => self.library(args, false),
            "remove_from_library" => {
                self.confirm("remove items from your Spotify library")?;
                self.library(args, true)
            }
            "playback" => self.playback(args),
            _ => bail!("unknown tool {name}"),
        }
    }

    fn get(&self, path: &str) -> Result<Value> {
        response_json(
            self.spotify
                .get(format!("{SPOTIFY_API}{path}"))
                .bearer_auth(&self.token)
                .send()?,
            "Spotify",
        )
    }

    fn list_playlists(&self) -> Result<Value> {
        let mut url = Some(format!("{SPOTIFY_API}/me/playlists?limit=50"));
        let mut rows = Vec::new();
        while let Some(next) = url.take() {
            let page = response_json(
                self.spotify.get(&next).bearer_auth(&self.token).send()?,
                "Spotify",
            )?;
            if let Some(items) = page["items"].as_array() {
                rows.extend(items.iter().map(|p| {
                    json!({
                        "id": p["id"], "name": p["name"], "public": p["public"],
                        "owner": p["owner"]["display_name"], "items": p["items"]["total"]
                    })
                }));
            }
            url = page["next"].as_str().map(str::to_string);
            if rows.len() >= 500 {
                break;
            }
        }
        Ok(Value::Array(rows))
    }

    fn search(&self, query: &str, limit: u64) -> Result<Value> {
        let limit = limit.to_string();
        let url = format!(
            "{SPOTIFY_API}/search?q={}&type=track,album,artist,playlist&limit={}",
            urlencode(query),
            limit
        );
        let value = response_json(
            self.spotify.get(url).bearer_auth(&self.token).send()?,
            "Spotify",
        )?;
        Ok(json!({
            "tracks": compact_items(&value["tracks"]["items"]),
            "albums": compact_items(&value["albums"]["items"]),
            "artists": compact_items(&value["artists"]["items"]),
            "playlists": compact_items(&value["playlists"]["items"])
        }))
    }

    fn playlist_items(&self, args: &Value) -> Result<Value> {
        let playlist = self.resolve_playlist(required(args, "playlist")?)?;
        let limit = optional_u64(args, "limit", 100).min(500) as usize;
        let mut url = Some(format!("{SPOTIFY_API}/playlists/{playlist}/items?limit=50"));
        let mut rows = Vec::new();
        while let Some(next) = url.take() {
            let page = response_json(
                self.spotify.get(&next).bearer_auth(&self.token).send()?,
                "Spotify",
            )?;
            if let Some(items) = page["items"].as_array() {
                rows.extend(items.iter().filter_map(|row| {
                    let item = if row["item"].is_object() {
                        &row["item"]
                    } else {
                        &row["track"]
                    };
                    (!item.is_null()).then(|| {
                        json!({
                            "uri": item["uri"],
                            "name": item["name"],
                            "artists": item["artists"].as_array().map(|xs| xs.iter().filter_map(|a| a["name"].as_str()).collect::<Vec<_>>().join(", ")),
                            "added_at": row["added_at"]
                        })
                    })
                }));
            }
            url = page["next"].as_str().map(str::to_string);
            if rows.len() >= limit {
                rows.truncate(limit);
                break;
            }
        }
        Ok(json!({"playlist_id": playlist, "items": rows}))
    }

    fn create_playlist(&self, args: &Value) -> Result<Value> {
        if args["public"].as_bool() == Some(true) {
            self.confirm("create a public playlist")?;
        }
        let body = json!({
            "name": required(args, "name")?,
            "public": args["public"].as_bool().unwrap_or(false),
            "description": args["description"].as_str().unwrap_or("Created with Myx AI")
        });
        response_json(
            self.spotify
                .post(format!("{SPOTIFY_API}/me/playlists"))
                .bearer_auth(&self.token)
                .json(&body)
                .send()?,
            "Spotify",
        )
    }

    fn update_playlist(&self, args: &Value) -> Result<Value> {
        let id = self.resolve_playlist(required(args, "playlist")?)?;
        let mut body = serde_json::Map::new();
        for key in ["name", "description"] {
            if let Some(value) = args[key].as_str() {
                body.insert(key.into(), json!(value));
            }
        }
        if let Some(value) = args["public"].as_bool() {
            body.insert("public".into(), json!(value));
        }
        if body.is_empty() {
            bail!("no playlist changes supplied");
        }
        response_empty(
            self.spotify
                .put(format!("{SPOTIFY_API}/playlists/{id}"))
                .bearer_auth(&self.token)
                .json(&body)
                .send()?,
            "Spotify",
        )?;
        Ok(json!({"updated": id}))
    }

    fn add_tracks(&self, args: &Value) -> Result<Value> {
        let playlist = self.resolve_playlist(required(args, "playlist")?)?;
        let uris = self.resolve_track_queries(array_strings(args, "tracks")?)?;
        for chunk in uris.chunks(100) {
            response_empty(
                self.spotify
                    .post(format!("{SPOTIFY_API}/playlists/{playlist}/items"))
                    .bearer_auth(&self.token)
                    .json(&json!({"uris": chunk}))
                    .send()?,
                "Spotify",
            )?;
        }
        Ok(json!({"playlist_id": playlist, "added": uris.len(), "uris": uris}))
    }

    fn remove_tracks(&self, args: &Value) -> Result<Value> {
        let playlist = self.resolve_playlist(required(args, "playlist")?)?;
        let uris = self.resolve_track_queries(array_strings(args, "tracks")?)?;
        for chunk in uris.chunks(100) {
            let items: Vec<Value> = chunk.iter().map(|uri| json!({"uri": uri})).collect();
            response_empty(
                self.spotify
                    .delete(format!("{SPOTIFY_API}/playlists/{playlist}/items"))
                    .bearer_auth(&self.token)
                    .json(&json!({"items": items}))
                    .send()?,
                "Spotify",
            )?;
        }
        Ok(json!({"playlist_id": playlist, "removed": uris.len(), "uris": uris}))
    }

    fn library(&self, args: &Value, remove: bool) -> Result<Value> {
        let uris = array_strings(args, "uris")?;
        for chunk in uris.chunks(40) {
            let joined = chunk.join(",");
            let url = format!("{SPOTIFY_API}/me/library?uris={}", urlencode(&joined));
            let req = if remove {
                self.spotify.delete(url)
            } else {
                self.spotify.put(url)
            };
            response_empty(req.bearer_auth(&self.token).send()?, "Spotify")?;
        }
        let mut result = serde_json::Map::new();
        result.insert(
            if remove { "removed" } else { "saved" }.to_string(),
            json!(uris.len()),
        );
        Ok(Value::Object(result))
    }

    fn playback(&self, args: &Value) -> Result<Value> {
        let action = required(args, "action")?;
        let (method, path) = match action {
            "pause" => ("PUT", "/me/player/pause"),
            "resume" => ("PUT", "/me/player/play"),
            "next" => ("POST", "/me/player/next"),
            "previous" => ("POST", "/me/player/previous"),
            _ => bail!("unsupported playback action {action}"),
        };
        let request = match method {
            "POST" => self.spotify.post(format!("{SPOTIFY_API}{path}")),
            _ => self.spotify.put(format!("{SPOTIFY_API}{path}")),
        };
        response_empty(request.bearer_auth(&self.token).send()?, "Spotify")?;
        Ok(json!({"action": action, "ok": true}))
    }

    fn resolve_playlist(&self, name_or_id: &str) -> Result<String> {
        if looks_like_spotify_id(name_or_id) {
            return Ok(name_or_id.to_string());
        }
        let list = self.list_playlists()?;
        let items = list.as_array().cloned().unwrap_or_default();
        let needle = name_or_id.to_lowercase();
        let exact: Vec<&Value> = items
            .iter()
            .filter(|p| {
                p["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name_or_id))
            })
            .collect();
        let matches: Vec<&Value> = if exact.is_empty() {
            items
                .iter()
                .filter(|p| {
                    p["name"]
                        .as_str()
                        .is_some_and(|n| n.to_lowercase().contains(&needle))
                })
                .collect()
        } else {
            exact
        };
        match matches.as_slice() {
            [one] => one["id"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| anyhow!("playlist has no id")),
            [] => bail!("playlist '{name_or_id}' not found"),
            _ => bail!("playlist name '{name_or_id}' is ambiguous; use its Spotify id"),
        }
    }

    fn resolve_track_queries(&self, queries: Vec<String>) -> Result<Vec<String>> {
        let mut uris = Vec::with_capacity(queries.len());
        for query in queries {
            if query.starts_with("spotify:track:") {
                uris.push(query);
                continue;
            }
            let result = self.search(&query, 1)?;
            let uri = result["tracks"][0]["uri"]
                .as_str()
                .ok_or_else(|| anyhow!("no track found for '{query}'"))?;
            uris.push(uri.to_string());
        }
        Ok(uris)
    }

    fn confirm(&self, action: &str) -> Result<()> {
        if self.assume_yes {
            return Ok(());
        }
        if !io::stdin().is_terminal() {
            bail!("confirmation required to {action}; rerun interactively or pass --yes")
        }
        print!("Confirm: {action}? [y/N] ");
        io::stdout().flush().ok();
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if matches!(
            answer.trim().to_lowercase().as_str(),
            "y" | "yes" | "j" | "ja"
        ) {
            Ok(())
        } else {
            bail!("cancelled by user")
        }
    }
}

fn tools() -> Value {
    json!([
        tool("get_profile", "Get the current Spotify user's profile.", json!({"type":"object","properties":{}})),
        tool("list_playlists", "List the user's playlists and their Spotify IDs.", json!({"type":"object","properties":{}})),
        tool("get_playlist_items", "List up to 500 items in one of the user's playlists. Use this to inspect, clean up, or edit existing contents.", json!({"type":"object","properties":{"playlist":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":500}},"required":["playlist"]})),
        tool("search", "Search Spotify for tracks, albums, artists, and playlists.", json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":25}},"required":["query"]})),
        tool("create_playlist", "Create an empty playlist and return its ID.", json!({"type":"object","properties":{"name":{"type":"string"},"public":{"type":"boolean"},"description":{"type":"string"}},"required":["name"]})),
        tool("update_playlist", "Rename a playlist or change its description/privacy. Playlist may be a unique name or ID.", json!({"type":"object","properties":{"playlist":{"type":"string"},"name":{"type":"string"},"public":{"type":"boolean"},"description":{"type":"string"}},"required":["playlist"]})),
        tool("add_tracks_to_playlist", "Add tracks to a playlist. Each track may be a Spotify track URI or a precise search query such as song plus artist.", json!({"type":"object","properties":{"playlist":{"type":"string"},"tracks":{"type":"array","items":{"type":"string"},"minItems":1}},"required":["playlist","tracks"]})),
        tool("remove_tracks_from_playlist", "Remove every occurrence of resolved tracks from a playlist. Requires user confirmation.", json!({"type":"object","properties":{"playlist":{"type":"string"},"tracks":{"type":"array","items":{"type":"string"},"minItems":1}},"required":["playlist","tracks"]})),
        tool("save_to_library", "Save Spotify URIs (tracks, albums, episodes, shows, audiobooks, users, or playlists) to the library.", json!({"type":"object","properties":{"uris":{"type":"array","items":{"type":"string"},"minItems":1}},"required":["uris"]})),
        tool("remove_from_library", "Remove Spotify URIs from the library. Requires user confirmation.", json!({"type":"object","properties":{"uris":{"type":"array","items":{"type":"string"},"minItems":1}},"required":["uris"]})),
        tool("playback", "Control an already active Spotify player. Spotify Premium may be required.", json!({"type":"object","properties":{"action":{"type":"string","enum":["pause","resume","next","previous"]}},"required":["action"]}))
    ])
}

fn tool(name: &str, description: &str, parameters: Value) -> Value {
    json!({"type":"function","name":name,"description":description,"parameters":parameters})
}

fn compact_items(items: &Value) -> Value {
    Value::Array(items.as_array().into_iter().flatten().filter(|v| !v.is_null()).map(|v| {
        let artists = v["artists"].as_array().map(|xs| xs.iter().filter_map(|a| a["name"].as_str()).collect::<Vec<_>>().join(", "));
        json!({"id":v["id"],"uri":v["uri"],"name":v["name"],"artists":artists,"owner":v["owner"]["display_name"]})
    }).collect())
}

fn output_text(response: &Value) -> Option<String> {
    let parts: Vec<&str> = response["output"]
        .as_array()?
        .iter()
        .filter(|item| item["type"] == "message")
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "output_text")
        .filter_map(|part| part["text"].as_str())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn response_json(response: Response, service: &str) -> Result<Value> {
    let status = response.status();
    let text = response.text()?;
    if !status.is_success() {
        let detail = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
            .unwrap_or_else(|| text.chars().take(300).collect());
        bail!("{service} HTTP {}: {detail}", status.as_u16());
    }
    serde_json::from_str(&text).with_context(|| format!("parse {service} response"))
}

fn response_empty(response: Response, service: &str) -> Result<()> {
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let text = response.text().unwrap_or_default();
    bail!(
        "{service} HTTP {}: {}",
        status.as_u16(),
        text.chars().take(300).collect::<String>()
    )
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("missing {key}"))
}

fn optional_u64(args: &Value, key: &str, default: u64) -> u64 {
    args[key].as_u64().unwrap_or(default)
}

fn array_strings(args: &Value, key: &str) -> Result<Vec<String>> {
    let values = args[key]
        .as_array()
        .ok_or_else(|| anyhow!("missing {key}"))?;
    let strings: Vec<String> = values
        .iter()
        .filter_map(|v| v.as_str())
        .map(str::to_string)
        .collect();
    if strings.is_empty() {
        bail!("{key} must not be empty");
    }
    Ok(strings)
}

fn looks_like_spotify_id(value: &str) -> bool {
    value.len() == 22 && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_response_text() {
        let value =
            json!({"output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}]});
        assert_eq!(output_text(&value).as_deref(), Some("done"));
    }

    #[test]
    fn spotify_ids_are_strict() {
        assert!(looks_like_spotify_id("1234567890123456789012"));
        assert!(!looks_like_spotify_id("spotify:playlist:abc"));
    }
}
