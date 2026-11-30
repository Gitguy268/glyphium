//! Other engines for the assistant's model, besides the built-in llama.cpp: omni.cpp (`omni
//! serve`), shimmy (Rust) and a Python engine (llama-cpp-python, through the `pyengine.py` that
//! LvW-harness and usb-llms share). Each runs as a local OpenAI-style server on 127.0.0.1 with
//! the same GGUF file, started on the first question and stopped with the app. Requests go
//! through curl, like the model download, so this adds no dependencies.

use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Builtin,
    Omni,
    Shimmy,
    Python,
}

pub const ENGINES: [Engine; 4] = [Engine::Builtin, Engine::Omni, Engine::Shimmy, Engine::Python];

impl Engine {
    pub fn id(self) -> &'static str {
        match self {
            Engine::Builtin => "builtin",
            Engine::Omni => "omni",
            Engine::Shimmy => "shimmy",
            Engine::Python => "python",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Engine::Builtin => "Built in (llama.cpp)",
            Engine::Omni => "omni.cpp",
            Engine::Shimmy => "shimmy (Rust)",
            Engine::Python => "Python (llama-cpp-python)",
        }
    }

    pub fn parse(s: &str) -> Option<Engine> {
        ENGINES.into_iter().find(|e| e.id() == s.trim().to_ascii_lowercase())
    }
}

/// The Python engine's server script, written next to its venv when it starts.
pub const PYENGINE: &str = include_str!("pyengine.py");

/// Where the Python engine's venv lives: `engines/python` in the settings folder.
pub fn python_dir() -> Option<PathBuf> {
    crate::config::dir().map(|d| d.join("engines").join("python"))
}

fn on_path(name: &str, extra: &[PathBuf]) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    dirs.extend(extra.iter().cloned());
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// The engine's program, if it is installed (Extras installs each one).
pub fn find(engine: Engine) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let common = [PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin"), home.join(".local/bin"), home.join(".cargo/bin")];
    match engine {
        Engine::Builtin => None,
        #[cfg(feature = "assist-omni")]
        Engine::Omni => Some(PathBuf::from("libomni")),
        #[cfg(not(feature = "assist-omni"))]
        Engine::Omni => on_path("omni", &common),
        Engine::Shimmy => on_path("shimmy", &common),
        Engine::Python => python_dir().map(|d| d.join("bin/python")).filter(|p| p.is_file()),
    }
}

/// A running engine. Dropping it stops the process.
pub struct Server {
    engine: Engine,
    model: PathBuf,
    port: u16,
    id: String,
    child: Child,
    /// With the `assist-omni` feature, omni runs in this process instead of as `omni serve`.
    #[cfg(feature = "assist-omni")]
    lib: Option<omni::Model>,
}

impl Server {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> Result<u16, String> {
    TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).map_err(|e| e.to_string())
}

/// curl with a body on stdin; returns the response body. Fails on HTTP errors.
fn curl(method: &str, url: &str, body: Option<&str>, timeout_s: u32) -> Result<String, String> {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--fail-with-body", "--max-time", &timeout_s.to_string(), "-X", method, "-H", "content-type: application/json"]);
    if body.is_some() {
        cmd.args(["--data-binary", "@-"]);
    }
    let mut child = cmd.arg(url).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("can't run curl: {e}"))?;
    if let (Some(b), Some(mut stdin)) = (body, child.stdin.take()) {
        let _ = stdin.write_all(b.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() { Ok(text) } else { Err(error_message(&text).unwrap_or_else(|| String::from_utf8_lossy(&out.stderr).trim().to_string())) }
}

fn error_message(body: &str) -> Option<String> {
    let at = body.find("\"message\"")?;
    json_string_after(&body[at + 9..])
}

/// Starts `engine` with `model`, or returns the one already running it.
pub fn ensure<'a>(slot: &'a mut Option<Server>, engine: Engine, model: &Path) -> Result<&'a Server, String> {
    if slot.as_ref().is_some_and(|s| s.engine == engine && s.model == model) {
        return Ok(slot.as_ref().unwrap());
    }
    *slot = None;
    #[cfg(feature = "assist-omni")]
    if engine == Engine::Omni {
        let lib = omni::Model::load(model, &omni::json!({"ctx": 2048})).map_err(|e| format!("omni: {}", e.message))?;
        // A placeholder process keeps Server's shape; `true` exits at once.
        let child = Command::new("true").spawn().map_err(|e| e.to_string())?;
        *slot = Some(Server { engine, model: model.to_path_buf(), port: 0, id: "omni".into(), child, lib: Some(lib) });
        return Ok(slot.as_ref().unwrap());
    }
    let bin = find(engine).ok_or_else(|| format!("{} isn't installed; Extras › Engines installs it", engine.label()))?;
    let port = free_port()?;
    let dir = model.parent().unwrap_or(Path::new("."));
    let mut cmd = Command::new(&bin);
    let health = match engine {
        Engine::Omni => {
            cmd.args(["serve", "--port", &port.to_string(), "--models"]).arg(dir);
            "/v1/health"
        }
        Engine::Shimmy => {
            cmd.args(["serve", "--bind", &format!("127.0.0.1:{port}"), "--ctx", "2048", "--model-path"]).arg(model);
            "/v1/models"
        }
        Engine::Python => {
            let script = python_dir().ok_or("no settings folder")?.join("pyengine.py");
            std::fs::write(&script, PYENGINE).map_err(|e| e.to_string())?;
            cmd.arg(&script).args(["--port", &port.to_string(), "--ctx", "2048", "--model"]).arg(model);
            "/health"
        }
        Engine::Builtin => return Err("the built-in engine runs in the app".into()),
    };
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("can't start {}: {e}", bin.display()))?;
    let mut server = Server {
        engine,
        model: model.to_path_buf(),
        port,
        id: "assistant".into(),
        child,
        #[cfg(feature = "assist-omni")]
        lib: None,
    };
    let base = format!("http://127.0.0.1:{port}");
    let started = Instant::now();
    while curl("GET", &format!("{base}{health}"), None, 2).is_err() {
        if let Ok(Some(status)) = server.child.try_wait() {
            return Err(format!("{} stopped while starting ({status})", engine.label()));
        }
        if started.elapsed() > Duration::from_secs(120) {
            return Err(format!("{} didn't start within two minutes", engine.label()));
        }
        thread::sleep(Duration::from_millis(250));
    }
    match engine {
        Engine::Omni => {
            let name = model.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            curl("POST", &format!("{base}/v1/load"), Some(&format!("{{\"path\":{},\"options\":{{\"ctx\":2048}}}}", json_string(name))), 120)?;
        }
        Engine::Shimmy => {
            // shimmy names the model itself.
            if let Ok(list) = curl("GET", &format!("{base}/v1/models"), None, 5)
                && let Some(at) = list.find("\"id\"")
                && let Some(id) = json_string_after(&list[at + 4..])
            {
                server.id = id;
            }
        }
        _ => {}
    }
    *slot = Some(server);
    Ok(slot.as_ref().unwrap())
}

/// One short, greedy chat completion.
pub fn ask(server: &Server, messages: &[(&'static str, String)]) -> Result<String, String> {
    #[cfg(feature = "assist-omni")]
    if let Some(lib) = &server.lib {
        let msgs: Vec<omni::Message> = messages.iter().map(|(role, content)| omni::Message::new(role, content)).collect();
        return lib.chat(&msgs, &omni::json!({"max_tokens": 80, "temperature": 0}), |_| true).map_err(|e| e.message);
    }
    let msgs: Vec<String> = messages.iter().map(|(role, content)| format!("{{\"role\":{},\"content\":{}}}", json_string(role), json_string(content))).collect();
    let body = format!("{{\"model\":{},\"messages\":[{}],\"max_tokens\":80,\"temperature\":0,\"stream\":false}}", json_string(&server.id), msgs.join(","));
    let reply = curl("POST", &format!("http://127.0.0.1:{}/v1/chat/completions", server.port), Some(&body), 120)?;
    let at = reply.find("\"content\"").ok_or("the engine gave no answer")?;
    json_string_after(&reply[at + 9..]).ok_or_else(|| "the engine's answer wasn't readable".into())
}

/// A JSON string literal.
pub fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Reads the JSON string that follows `: ` at the start of `rest` (after a key).
pub fn json_string_after(rest: &str) -> Option<String> {
    let start = rest.find('"')?;
    let mut chars = rest[start + 1..].chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    let mut code = u32::from_str_radix(&hex, 16).ok()?;
                    // A surrogate pair: read the second half.
                    if (0xD800..0xDC00).contains(&code) {
                        let rest: String = chars.by_ref().take(6).collect();
                        let low = u32::from_str_radix(rest.strip_prefix("\\u")?, 16).ok()?;
                        code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                    }
                    out.push(char::from_u32(code)?);
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip() {
        let s = "say \"hi\"\n\tback\\slash é 😀";
        let j = json_string(s);
        assert_eq!(json_string_after(&format!(": {j}")).unwrap(), s);
        assert_eq!(json_string_after(r#": "aé😀b""#).unwrap(), "aé😀b");
    }

    #[test]
    fn reads_an_answer_and_an_error() {
        let reply = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"CMD: ls -la\n"}}]}"#;
        let at = reply.find("\"content\"").unwrap();
        assert_eq!(json_string_after(&reply[at + 9..]).unwrap(), "CMD: ls -la\n");
        assert_eq!(error_message(r#"{"error":{"message":"no model loaded"}}"#).unwrap(), "no model loaded");
    }

    #[test]
    fn engines_parse() {
        assert_eq!(Engine::parse("Omni"), Some(Engine::Omni));
        assert_eq!(Engine::parse("vllm"), None);
        for e in ENGINES {
            assert_eq!(Engine::parse(e.id()), Some(e));
        }
    }

    /// Asks each installed engine for a command with a real model:
    /// `GLYPHIUM_TEST_ENGINE_MODEL=model.gguf cargo test -p glyphium engines_answer -- --ignored`
    #[test]
    #[ignore]
    fn engines_answer() {
        let Ok(model) = std::env::var("GLYPHIUM_TEST_ENGINE_MODEL") else { return };
        let messages = crate::assist::messages("list the files in this folder, newest first", crate::assist::System::Mac, "zsh");
        for engine in [Engine::Omni, Engine::Shimmy, Engine::Python] {
            if find(engine).is_none() {
                eprintln!("{}: not installed, skipped", engine.id());
                continue;
            }
            let mut slot = None;
            let server = ensure(&mut slot, engine, Path::new(&model)).unwrap_or_else(|e| panic!("{}: {e}", engine.id()));
            let reply = ask(server, &messages).unwrap_or_else(|e| panic!("{}: {e}", engine.id()));
            eprintln!("{}: {reply:?}", engine.id());
            assert!(crate::assist::parse_reply(&reply).is_some(), "{}: {reply:?}", engine.id());
        }
    }

    #[test]
    fn pyengine_is_the_shared_copy() {
        // pyengine.py is shared with LvW-harness and usb-llms; change all three together.
        assert!(PYENGINE.contains("class ThinkSplitter") && PYENGINE.contains("def pcm16k"));
    }
}
