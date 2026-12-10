//! Other engines for the assistant's model, besides the built-in llama.cpp: omni.cpp (`omni
//! serve`), shimmy (Rust), a Python engine (llama-cpp-python, through the `pyengine.py` that
//! LvW-harness and usb-llms share), colibri and mistral.rs. Each runs as a local OpenAI-style
//! server on 127.0.0.1 with the same GGUF file, started on the first question and stopped with
//! the app. Strata, exo and ktransformers run only their own models: the assistant uses the id in
//! `assist_engine_model`, starting a Strata found on this computer or connecting to exo and
//! ktransformers. Requests go through curl, like the model download, so this adds no dependencies.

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
    Colibri,
    Mistralrs,
    Strata,
    Exo,
    Kt,
}

pub const ENGINES: [Engine; 9] = [Engine::Builtin, Engine::Omni, Engine::Shimmy, Engine::Python, Engine::Colibri, Engine::Mistralrs, Engine::Strata, Engine::Exo, Engine::Kt];

impl Engine {
    pub fn id(self) -> &'static str {
        match self {
            Engine::Builtin => "builtin",
            Engine::Omni => "omni",
            Engine::Shimmy => "shimmy",
            Engine::Python => "python",
            Engine::Colibri => "colibri",
            Engine::Mistralrs => "mistralrs",
            Engine::Strata => "strata",
            Engine::Exo => "exo",
            Engine::Kt => "kt",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Engine::Builtin => "Built in (llama.cpp)",
            Engine::Omni => "omni.cpp",
            Engine::Shimmy => "shimmy (Rust)",
            Engine::Python => "Python (llama-cpp-python)",
            Engine::Colibri => "colibri",
            Engine::Mistralrs => "mistral.rs",
            Engine::Strata => "Strata (its own models)",
            Engine::Exo => "exo (its own models)",
            Engine::Kt => "ktransformers (its own models)",
        }
    }

    /// Runs only its own models, named by `assist_engine_model`; never gets the GGUF.
    pub fn own_models(self) -> bool {
        matches!(self, Engine::Strata | Engine::Exo | Engine::Kt)
    }

    /// Where an own-model engine answers: Strata's, exo's and ktransformers' default ports.
    fn own_port(self) -> u16 {
        match self {
            Engine::Exo => 52415,
            Engine::Kt => 30000,
            _ => 8080,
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
        Engine::Colibri => on_path("coli", &common),
        Engine::Mistralrs => on_path("mistralrs", &common),
        Engine::Strata => on_path("strata", &common),
        // Started by you; the assistant only connects.
        Engine::Exo | Engine::Kt => Some(PathBuf::from("connect")),
    }
}

/// colibri's engine needs libomp on a Mac (`brew install libomp`).
pub fn needs(engine: Engine) -> Option<&'static str> {
    let libomp = ["/opt/homebrew/opt/libomp/lib/libomp.dylib", "/usr/local/opt/libomp/lib/libomp.dylib"];
    (engine == Engine::Colibri && cfg!(target_os = "macos") && !libomp.iter().any(|p| Path::new(p).is_file())).then_some("libomp (brew install libomp)")
}

/// A running engine. Dropping it stops the process.
pub struct Server {
    engine: Engine,
    model: PathBuf,
    port: u16,
    id: String,
    child: Child,
    /// A Strata this app started is stopped with `strata launch --stop` when dropped.
    strata: Option<PathBuf>,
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
        if let Some(strata) = &self.strata {
            let _ = Command::new(strata).args(["launch", "--stop"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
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

/// The ids an OpenAI-style server lists, or None if it doesn't answer.
fn model_ids(base: &str) -> Option<Vec<String>> {
    let list = curl("GET", &format!("{base}/v1/models"), None, 3).ok()?;
    let mut ids = Vec::new();
    let mut rest = list.as_str();
    while let Some(at) = rest.find("\"id\"") {
        rest = &rest[at + 4..];
        ids.extend(json_string_after(rest));
    }
    Some(ids)
}

/// Uses Strata, exo or ktransformers with `id`, one of the models it lists. A Strata that isn't
/// serving yet is started, never with `--yes`: a missing model pack is the user's download.
fn connect<'a>(slot: &'a mut Option<Server>, engine: Engine, id: &str) -> Result<&'a Server, String> {
    let port = engine.own_port();
    let base = format!("http://127.0.0.1:{port}");
    let mut strata = None;
    let mut ids = model_ids(&base);
    if ids.is_none() && engine == Engine::Strata {
        let bin = find(Engine::Strata).ok_or("Strata isn't installed; Extras › Engines installs it")?;
        let mut launch = Command::new(&bin).args(["launch", "--access", "local", "--port", &port.to_string(), "--no-tui"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("can't start Strata: {e}"))?;
        strata = Some(bin);
        let started = Instant::now();
        while ids.is_none() {
            // `strata launch --no-tui` returns once its server runs on its own; only a failure ends the wait.
            if let Ok(Some(status)) = launch.try_wait()
                && !status.success()
            {
                return Err("Strata didn't start. If it has no model pack yet, run `strata launch` once in a tab to pick one".into());
            }
            if started.elapsed() > Duration::from_secs(600) {
                return Err("Strata didn't answer within ten minutes".into());
            }
            thread::sleep(Duration::from_secs(1));
            ids = model_ids(&base);
        }
    }
    let ids = ids.ok_or_else(|| format!("{} isn't running on {base}; start it first", engine.label()))?;
    if id.is_empty() || !ids.iter().any(|m| m == id) {
        return Err(format!("set assist_engine_model to one of {}'s models: {}", engine.id(), ids.join(", ")));
    }
    // A placeholder process keeps Server's shape; `true` exits at once.
    let child = Command::new("true").spawn().map_err(|e| e.to_string())?;
    *slot = Some(Server {
        engine,
        model: PathBuf::from(id),
        port,
        id: id.to_string(),
        child,
        strata,
        #[cfg(feature = "assist-omni")]
        lib: None,
    });
    Ok(slot.as_ref().unwrap())
}

/// Starts `engine` with `model`, or returns the one already running it. Engines with their own
/// models use `own_model` (an id they list) and ignore `model`.
pub fn ensure<'a>(slot: &'a mut Option<Server>, engine: Engine, model: &Path, own_model: &str) -> Result<&'a Server, String> {
    let key = if engine.own_models() { PathBuf::from(own_model) } else { model.to_path_buf() };
    if slot.as_ref().is_some_and(|s| s.engine == engine && s.model == key) {
        return Ok(slot.as_ref().unwrap());
    }
    *slot = None;
    if engine.own_models() {
        return connect(slot, engine, own_model);
    }
    if let Some(need) = needs(engine) {
        return Err(format!("{} needs {need}", engine.label()));
    }
    #[cfg(feature = "assist-omni")]
    if engine == Engine::Omni {
        let lib = omni::Model::load(model, &omni::json!({"ctx": 2048})).map_err(|e| format!("omni: {}", e.message))?;
        // A placeholder process keeps Server's shape; `true` exits at once.
        let child = Command::new("true").spawn().map_err(|e| e.to_string())?;
        *slot = Some(Server { engine, model: model.to_path_buf(), port: 0, id: "omni".into(), child, strata: None, lib: Some(lib) });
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
        Engine::Colibri => {
            // `coli import` stores the GGUF's absolute path, so import at every start (it links, so it's quick).
            let out = crate::config::dir().ok_or("no settings folder")?.join("engines").join("colibri").join(format!("{}.colibri", model.file_stem().and_then(|s| s.to_str()).unwrap_or("model")));
            let _ = std::fs::remove_dir_all(&out);
            let _ = std::fs::create_dir_all(out.parent().unwrap());
            let import = Command::new(&bin).arg("import").arg(model).arg("--out").arg(&out).output().map_err(|e| format!("can't run coli: {e}"))?;
            if !import.status.success() {
                let err = String::from_utf8_lossy(&import.stderr);
                return Err(format!("colibri couldn't import the model: {}", err.trim().lines().last().unwrap_or("")));
            }
            cmd.arg("serve").arg("--model").arg(&out).args(["--host", "127.0.0.1", "--port", &port.to_string(), "--model-id", "assistant"]);
            "/v1/models"
        }
        Engine::Mistralrs => {
            // mistral.rs listens on 0.0.0.0 unless told otherwise.
            cmd.args(["--token-source", "none", "serve", "--host", "127.0.0.1", "-p", &port.to_string(), "--format", "gguf", "-m"]).arg(dir).arg("-f").arg(model.file_name().unwrap_or_default());
            "/v1/models"
        }
        Engine::Builtin | Engine::Strata | Engine::Exo | Engine::Kt => return Err("this engine doesn't run here".into()),
    };
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("can't start {}: {e}", bin.display()))?;
    let mut server = Server {
        engine,
        model: model.to_path_buf(),
        port,
        id: if engine == Engine::Mistralrs { "default".into() } else { "assistant".into() },
        child,
        strata: None,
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
    // mistral.rs runs a Qwen3-style model with thinking on unless asked, which spends the 80 tokens.
    let no_think = if server.engine == Engine::Mistralrs { ",\"chat_template_kwargs\":{\"enable_thinking\":false}" } else { "" };
    let body = format!("{{\"model\":{},\"messages\":[{}],\"max_tokens\":80,\"temperature\":0,\"stream\":false{no_think}}}", json_string(&server.id), msgs.join(","));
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
        for engine in [Engine::Omni, Engine::Shimmy, Engine::Python, Engine::Colibri, Engine::Mistralrs] {
            if find(engine).is_none() {
                eprintln!("{}: not installed, skipped", engine.id());
                continue;
            }
            let mut slot = None;
            let server = ensure(&mut slot, engine, Path::new(&model), "").unwrap_or_else(|e| panic!("{}: {e}", engine.id()));
            let reply = ask(server, &messages).unwrap_or_else(|e| panic!("{}: {e}", engine.id()));
            eprintln!("{}: {reply:?}", engine.id());
            assert!(crate::assist::parse_reply(&reply).is_some(), "{}: {reply:?}", engine.id());
        }
    }

    /// A one-shot fake OpenAI server answering /v1/models, on a free port.
    fn fake_models(body: &'static str) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let _ = std::io::Read::read(&mut s, &mut buf);
                let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            }
        });
        port
    }

    #[test]
    fn own_model_engines_pick_by_id() {
        let port = fake_models(r#"{"data":[{"id":"qwen3.8-flash"},{"id":"mlx-community/Llama-3.2-1B"}]}"#);
        let base = format!("http://127.0.0.1:{port}");
        assert_eq!(model_ids(&base).unwrap(), ["qwen3.8-flash", "mlx-community/Llama-3.2-1B"]);
        assert!(model_ids("http://127.0.0.1:1").is_none());
        assert!(Engine::Exo.own_models() && !Engine::Colibri.own_models());
        assert!(find(Engine::Exo).is_some(), "exo and kt need no install");
    }

    #[test]
    fn pyengine_is_the_shared_copy() {
        // pyengine.py is shared with LvW-harness and usb-llms; change all three together.
        assert!(PYENGINE.contains("class ThinkSplitter") && PYENGINE.contains("def pcm16k"));
    }
}
