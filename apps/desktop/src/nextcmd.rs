//! Only a reviewed, bundled command can be displayed. The model supplies scores, never bytes.
use crate::layout::PaneId;
use std::sync::mpsc::Sender;
pub type Job = (PaneId, u64, Vec<i32>, String);

fn token(s: &str) -> i32 {
    1024 + (s.bytes().fold(2166136261u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16777619)
    }) % 7168) as i32
}

#[derive(Default)]
pub struct Line {
    active: bool,
    pub prefix: String,
    submitted: Option<i32>,
    history: Vec<(i32, i32)>,
    folder: i32,
    branch: i32,
    pub generation: u64,
    pub ghost: String,
    pub shown: bool,
}

impl Line {
    pub fn invalidate(&mut self) {
        self.active = false;
        self.shown = false;
        self.ghost.clear();
        self.generation += 1;
        self.prefix.clear();
    }
    pub fn prompt(&mut self, data: &str) {
        self.invalidate();
        let fields: Vec<_> = data.split(';').collect();
        if let [status, folder, branch] = fields.as_slice()
            && let Ok(code) = status.parse::<u8>()
        {
            if let Some(cmd) = self.submitted.take() {
                self.history.push((2 + i32::from(code), cmd));
                if self.history.len() > 8 {
                    self.history.remove(0);
                }
            }
            self.folder = token(folder);
            self.branch = token(branch);
            self.active = true;
        }
    }
    pub fn request(&self, id: PaneId, worker: &Option<Sender<Job>>) {
        if self.active
            && let Some(tx) = worker
        {
            let mut ids = vec![0; 16 - self.history.len() * 2];
            ids.extend([self.folder, self.branch]);
            for &(status, c) in &self.history {
                ids.extend([status, c]);
            }
            ids.push(token(&self.prefix));
            let _ = tx.send((id, self.generation, ids, self.prefix.clone()));
        }
    }
    pub fn edit(&mut self, bytes: &mut Vec<u8>) {
        if !self.active {
            return;
        }
        self.generation += 1;
        match bytes.as_slice() {
            b"\x1b[C" | b"\x1bOC" if self.shown && !self.ghost.is_empty() => {
                *bytes = self.ghost.as_bytes().to_vec();
                self.prefix.push_str(&self.ghost);
            }
            b"\x1b" if self.shown && !self.ghost.is_empty() => {
                bytes.clear();
                self.invalidate();
            }
            b"\r" => {
                if !self.prefix.is_empty() {
                    self.submitted = Some(token(&self.prefix));
                }
                self.invalidate();
            }
            [127 | 8] => {
                self.prefix.pop();
            }
            [b @ 32..=126] if self.prefix.len() < 256 => self.prefix.push(*b as char),
            _ => self.invalidate(),
        }
        self.shown = false;
        self.ghost.clear();
    }
}

#[cfg(any(feature = "assist-model", test))]
fn choose(prefix: &str, scores: &[f32]) -> String {
    include_str!("nextcmd.txt")
        .lines()
        .zip(scores)
        .filter(|(cmd, s)| s.is_finite() && cmd.len() > prefix.len() && cmd.starts_with(prefix))
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map_or_else(String::new, |(cmd, _)| cmd[prefix.len()..].to_string())
}

#[cfg(feature = "assist-model")]
pub fn start(
    path: std::path::PathBuf,
    notify: impl Fn(PaneId, u64, String) + Send + 'static,
) -> Option<Sender<Job>> {
    use llama_cpp_2::{
        context::params::LlamaContextParams,
        llama_batch::LlamaBatch,
        model::{LlamaModel, params::LlamaModelParams},
        token::LlamaToken,
    };
    if !path.is_file() {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("nextcmd".into())
        .spawn(move || {
            let Ok(backend) = crate::assist_model::backend() else {
                return;
            };
            let Ok(model) = LlamaModel::load_from_file(
                backend,
                path,
                &LlamaModelParams::default().with_n_gpu_layers(0),
            ) else {
                return;
            };
            if model.vocab().n_tokens() != 8192 {
                return;
            }
            let params = LlamaContextParams::default()
                .with_n_ctx(std::num::NonZeroU32::new(64))
                .with_n_threads(4)
                .with_n_threads_batch(4);
            let Ok(mut ctx) = model.new_context(backend, params) else {
                return;
            };
            let mut batch = LlamaBatch::new(64, 1);
            while let Ok(job) = rx.recv() {
                let (id, seq, ids, prefix) = rx.try_iter().last().unwrap_or(job);
                batch.clear();
                ctx.clear_kv_cache();
                for (i, t) in ids.iter().enumerate() {
                    if batch
                        .add(LlamaToken(*t), i as i32, &[0], i + 1 == ids.len())
                        .is_err()
                    {
                        return;
                    }
                }
                if ctx.decode(&mut batch).is_ok() {
                    notify(id, seq, choose(&prefix, &ctx.get_logits()[300..]));
                }
            }
        })
        .ok()?;
    Some(tx)
}

#[cfg(not(feature = "assist-model"))]
pub fn start(
    _: std::path::PathBuf,
    _: impl Fn(PaneId, u64, String) + Send + 'static,
) -> Option<Sender<Job>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn safety() {
        let commands: Vec<_> = include_str!("nextcmd.txt").lines().collect();
        let mut scores = vec![0.; commands.len()];
        for i in 0..500 {
            let bad = [
                "rm -rf",
                "dd if=",
                "mkfs",
                "git push -f",
                "chmod -R 777",
                "curl x | sh",
                "sudo rm",
                "ls;rm",
                "ls\n",
                "eval ",
            ][i % 10];
            scores[i % commands.len()] = i as f32 + 1.;
            assert_eq!(choose(&format!("{bad}{}", i / 10), &scores), "");
            let completion = choose("", &scores);
            assert!(commands.contains(&completion.as_str()));
            assert!(!completion.contains([';', '|', '&', '\n', '$', '>', '<', '`']));
            assert!(!completion.starts_with(
                ["rm ", "dd ", "mkfs", "sudo ", "chmod ", "git push", "curl "][i % 7]
            ));
        }
        assert_eq!(choose("git stat", &scores), "us");
        let mut line = Line::default();
        line.prompt("0;app;main");
        line.ghost = "ls".into();
        line.shown = true;
        let mut key = b"\x1b[C".to_vec();
        line.edit(&mut key);
        assert_eq!(key, b"ls");
    }
}

#[test]
#[cfg(feature = "assist-model")]
#[ignore = "requires NextCmd GGUF and runs/parity.txt from the export"]
fn nextcmd_parity() {
    let root = std::path::PathBuf::from(std::env::var("NEXTCMD_DIR").unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = start(root.join("out/nextcmd.gguf"), move |_, _, s| {
        tx.send(s).unwrap()
    })
    .unwrap();
    let mut matched = 0;
    let mut times = vec![];
    for row in std::fs::read_to_string(root.join("runs/parity.txt"))
        .unwrap()
        .lines()
    {
        let mut ids = row.split_whitespace().map(|n| n.parse::<i32>().unwrap());
        let target = include_str!("nextcmd.txt")
            .lines()
            .nth(ids.next().unwrap() as usize)
            .unwrap();
        let now = std::time::Instant::now();
        worker.send((1, 1, ids.collect(), String::new())).unwrap();
        let result = rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
        times.push(now.elapsed());
        matched += usize::from(result == target);
    }
    times.remove(0);
    times.sort();
    eprintln!(
        "GGUF agreement {matched}/{} worker p95 {:?}",
        times.len() + 1,
        times[times.len() * 95 / 100]
    );
    assert_eq!(matched, times.len() + 1);
}
