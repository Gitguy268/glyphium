# Glyphium progress log

Build plan: `~/terminal-research-handoff/CLAUDE-BUILD-PLAN.md` (read `CLAUDE-START-HERE.md` first).
Apple decompiler output stays in the handoff folder and never enters this repo.

## 2026-10-25: M0 started

Done:
- Name chosen by the user: Glyphium. Repo created at `~/glyphium` (MIT, local only; do not push until the user says so).

Toolchain found on this Mac (Apple M4, macOS 27.0.1):
- Rust 1.99.1 (Homebrew first on PATH; rustup toolchain with `wasm32-unknown-unknown` is in `~/.cargo/bin`, so put that first for WASM builds).
- wasm-bindgen 0.2.129, trunk, Node 26.12.1, Docker 29.9.1, cmake. Not installed: zig, wasm-pack, vttest.
- Playwright Chromium with WebGPU: launch with `--enable-unsafe-webgpu --use-angle=metal` (Playwright lives in `~/vinyl-player-realistic-map/*/test/node_modules`).

Bake-off inputs checked:
- libghostty-vt: Ghostty main is 1.3.2-dev and needs Zig >= 0.17.0.
  Zig 0.17.0 for aarch64-macos: https://ziglang.org/download/0.17.0/zig-aarch64-macos-0.17.0.tar.xz,
  sha256 b607e9b9234790a008116ae5bdb71c6243b84b9fb42a53a9e70fde41c06c536a. Unpack it into `.tools/`, not system-wide.
  WASM build: `zig build -Demit-lib-vt -Dtarget=wasm32-freestanding -Doptimize=ReleaseSmall` writes `zig-out/bin/ghostty-vt.wasm`.
  Interactive feature set: `-Dvt-features=-all,+render-state,+input-encode,+selection,+color`. It has a render-state API that a renderer can consume.
- alacritty_terminal: latest on crates.io is 0.26.0.
- wezterm term crate: not on crates.io; use a git dependency on wezterm/wezterm (`term/`), pinned to a commit.

Next (M0):
1. Fixture generator (deterministic bytes: ASCII/SGR flood, CJK/emoji/combining, long lines, TUI redraw, scroll regions, 100k lines).
2. TabShell baseline: xterm.js 6.0.0 + WebGL addon 0.19.0 installed here in `bench/web-baseline` (do not touch `~/tabshell`); measure parse and render throughput in headless Chromium; save the environment manifest and raw results.

Next (M1): adapter trait and a final-state hash for the three cores; chunk-invariance, native throughput, wasm32 build in a Web Worker, sizes; then `docs/adr/0001-core.md`.

## 2026-10-25: M0 baseline

- `cargo run --release -p glyphium-fixtures` writes 5 deterministic fixtures (2.4–11.4 MB). `fixtures/MANIFEST.txt` holds their SHA-256; two runs produced identical bytes.
- `bench/web`: xterm.js 6.0.0 + WebGL 0.19.0 with TabShell's options, in Playwright Chromium 153 (headless, ANGLE Metal on the M4). `npm run baseline` → `bench/results/2026-10-25-xterm-baseline/`.
  - 20 trials after 3 warmups, randomized order, 4 KiB chunks. Medians: 25 MB/s ASCII, 25–30 MB/s long lines, 20–22 MB/s TUI redraw, 16–18 MB/s Unicode, **3.4–3.6 MB/s truecolor SGR**, with 83 ms median frame gaps (the main thread is blocked while parsing).
  - Caveat: Zig/Ghostty/cargo downloads ran during this run. Re-run alongside Glyphium before any comparison is claimed.
- **xterm.js 6.0.0 bug found:** when a `Uint8Array` write ends after the 2nd of the 3 UTF-8 bytes of U+200D (ZWJ), the ZWJ is dropped (`👩‍👧` becomes `👩👧`). Splits at other bytes are fine, and so is the string path TabShell uses (`TextDecoder` with `stream: true`). So the TabShell backlog item "pass Uint8Array straight to term.write" must not ship on 6.0.0. Reporting it upstream is outward-facing, so ask the user first.

## 2026-10-26: M1 core bake-off (ADR 0001 proposed)

Result: **libghostty-vt proposed** (`docs/adr/0001-core.md`, status Proposed). It adds Zig to the toolchain, so the user signs off before M2 builds on it.
- Ghostty commit: `cec8b92f1ecd176a20a56aa405021e7ae991b996`. Builds: `.tools/ghostty/zig-out` (native ReleaseFast), `zig-out-wasm` (wasm32 ReleaseSmall), `zig-out-wasm-interactive` (size check only).
- `bench/bakeoff`: one `Core` trait over the three cores, with these commands:
  - `invariance [--mode2027]`
  - `dump`
  - `diff --core X --chunking split-N`
  - `hashes`
  - `probe`
  - `throughput`
- `bench/bakeoff/build-wasm.sh` makes one wasm build per core. `bench/web/run-bakeoff.mjs` runs them in a Web Worker and compares the hashes with native.
- Fixture `edge-cases` added (3.4 KB, split at every byte). MANIFEST updated.
- Vendored and patched in `third_party/` (see its README):
  - alacritty_terminal: wasm32 gating;
  - termwiz and wezterm-escape-parser: wasm32;
  - wezterm-term: synchronous replies;
  - vte 0.15.0: split-UTF-8 fix, alacritty/vte#159, already known upstream, so nothing to report.
- Findings:
  - Ghostty passes every invariance run, with mode 2027 off and on.
  - Native and wasm hashes are identical for all three cores.
  - wezterm-term breaks grapheme clusters split across writes.
  - Ghostty's default scrollback byte limit kept only about 565 lines, so the adapter removes it.
- Not done: vttest (moves to M2), Windows Zig CI, and a throughput re-run on an idle machine (load average was about 5).
- Disk ran out once during this session (1 GB free). `target/` regrows to about 2–3 GB. `bench/results/2026-10-25-bakeoff/invariance-big.log` is a stale, untracked log from the pre-fix run.

## 2026-11-01: M1 closed

- ADR 0001 accepted (user replied "build"). FFI moved to `crates/core-ffi`; bake-off hashes unchanged after the move.
- `crates/terminal-core`: frames through Ghostty's render-state API, dirty rows only, mode 2027 on by default, replies drained in order.
- `crates/terminal-render`: wgpu instanced quads, cosmic-text + swash shaping, one bounded 2048px page each for mask and colour glyphs (clear-all eviction), block and box characters drawn as rectangles.
- `crates/terminal-wasm`: browser build, 2.87 MB wasm / 1.16 MB gzip with the four bundled fonts.
- **M1 text gate:** the demo frame rendered by native Metal and by WebGPU in Playwright Chromium on the Apple M4 (`metal-3`, not a fallback adapter) differs in 0 of 384,000 pixels (`bench/results/2026-11-01-render/`). Run: `bench/web/build-render.sh`, build the `render_png` example, `node bench/web/run-render.mjs OUT`.
- The trimmed Ghostty feature set is not used: it lacks `ghostty_cell_get`, which frames need for cell widths.

## 2026-11-01: input layer (M3 next)

- `crates/terminal-core/src/input.rs`: key, mouse, focus and paste encoding through Ghostty's encoders; viewport scrolling; selection and selection text. W3C key names map to Ghostty keys, so winit and browser events share one table. 13 core tests pass.
- Next, in order:
  1. `crates/session-host` (portable-pty 0.9): reader thread with a bounded queue, writer thread, generation-tagged events; test against a real bash, then vim, less, htop and tmux.
  2. `apps/desktop` (winit 0.30 + wgpu): single pane first, surface format without the sRGB suffix, draw only when `Renderer::update` returns true; then tabs, splits, IME.
  3. Renderer tests: idle draws nothing, only dirty rows rebuild, atlas eviction, device loss.
  4. M2: vttest and a fuzz corpus, driven through the PTY layer. Web client: canvas surface and input bridge.
- Known gaps (both since closed: `crates/terminal-render/tests/gpu.rs`, and the paste banner in `apps/desktop`): `crates/terminal-render` has no automated tests yet (M1 evidence is the pixel comparison). Unbracketed multi-line paste has `paste_needs_confirmation` but no UI uses it yet.
- Open questions for the user: report the wezterm grapheme-split bug and the xterm.js 6.0.0 ZWJ bug upstream? Delete the stale `bench/results/2026-10-25-bakeoff/invariance-big.log`?

## 2026-11-01: colour themes

- `crates/terminal-core/src/theme.rs`: Nujabes and Ye: Graduation. `Terminal::set_theme(Some(&theme))` sets Ghostty's default foreground, background, cursor and first 16 palette entries; `None` restores the defaults. Colours a program set through OSC survive a change. `set_theme` bumps a generation that `update_frame` compares, because a palette-only change leaves Ghostty's render state clean.
- `Frame::selection`: the renderer uses it as the selection background, and still inverts when it is `None`, so the default look is unchanged.
- Exposed as `WebTerminal::set_theme(name)` and `render_png --theme NAME`. No picker yet: `apps/desktop` needs a config or menu to call `set_theme`.
- Default demo frame re-checked: 0 of 384,000 pixels differ between native and browser. Both themes through `set_theme` also differ in 0 pixels. Credits are in NOTICE.

## 2026-11-01: desktop app runs; M2 fuzzing

Stopped at 3.0 GB free (limit 5 GB; several sessions share this disk). Nothing here is committed: `crates/terminal-render/src/lib.rs` and `Cargo.*` also hold the themes session's changes.

- `apps/desktop` (binary `glyphium`): tabs, splits, zoom, clipboard, paste confirmation, IME preedit, GPU-loss recovery. `tests/e2e/run.sh [OUT_DIR] [names]` runs 9 scripts through the real window, Metal, PTY and `/bin/bash`; all exit 0 on the final binary, using `target/release/glyphium`. Screenshots were read by eye for splits, CJK and emoji, the paste banner, vim and GPU loss.
- Fixed while verifying:
  - wgpu 30 presents through `queue.present`.
  - Offscreen readback used a fixed format, which crashed on the window's BGRA pipeline.
  - The device-lost callback needs a poll, so `redraw` polls first.
  - Pressing Cmd alone cancelled the paste banner, so Cmd+V could never confirm. This fix is by code reading: scripts enter past the OS event and do not press real keys.
- `[profile.release] debug = 0` (was 1) to save disk.
- `crates/terminal-core/tests/fuzz.rs`: seeded hostile streams. 1000 seeds each pass: well-formed frames under resizes and user actions, chunking changes neither screen nor replies, incremental frames equal a full read (585,145 of 5,738,027 rows rebuilt, so dirty tracking was exercised), 16 MB control strings stay bounded. Run with `FUZZ_SEEDS=1000 cargo test --release -p glyphium-terminal-core --test fuzz`.
- Not tested:
  - Real OS input: physical keys, IME composition, Cmd shortcuts, clicking hyperlinks, mouse reporting to programs. Selection and wheel are scripted past the OS event.
  - tmux and htop (not installed here); only vim and less ran as full-screen programs inside the app.
  - Linux and Windows.
  - A steady cursor drawing nothing: `idle.script` allows up to 7 draws, the same as the blink rate, and does not print the count, so a redraw on every blink tick would pass. Next time set `\e[2 q`, expect 0 draws and print the count.
- Blocked: vttest. The permission system refused downloading and compiling it, so M2's vttest gate is open.
- Next, in order: user try-out of real input; vttest once allowed; web client (canvas surface, input bridge; needs a wasm build, so free disk first); theme choice in `apps/desktop`.

## 2026-11-08: command queue, themes and config, CI

- **Command queue** (`apps/desktop/src/queue.rs`). Cmd+Shift+Enter opens a "Queue next:" line in the top bar. A queued command is typed into the shell once the shell is back at its prompt.
  - Detection: `Session::shell_idle()` in session-host compares the PTY's foreground process group (`tcgetpgrp` through portable-pty) with the shell's pid. A real bash test covers idle, then busy during `sleep 1`, then idle again.
  - One command per completion. The next one waits until the last was seen busy and the shell is idle again, or, for builtins, until output has been quiet for 150 ms. So `head -n1` cannot eat the next queued command; `queue.script` checks exactly that.
  - Command text and Enter go as two writes, Enter after the echo (or 50 ms). Sent together, bash 3.2's readline redraws the line after Enter and glues the output to a second copy of the command. zsh never had the problem.
  - Turned off when `-e` runs a program that is not a shell. Windows returns `None`, so it is off there too. A builtin waiting on input (`read`) looks idle.
  - The queue is polled every 100 ms only while some pane has one, so an idle terminal still wakes for nothing.
- **Config file** (`apps/desktop/src/config.rs`): `font_size`, `theme`, `scrollback` from `--config`, `$GLYPHIUM_CONFIG` or `~/.config/glyphium/config.toml`. Bad lines print a warning and keep the default. Cmd+Shift+T (Ctrl+Shift+Alt+T elsewhere) cycles default, Nujabes, Graduation; new panes get the current theme. `tests/e2e/run.sh` passes `--config /nonexistent`.
- **Idle test** now sets a steady cursor and expects 0 draws, printing the count. Another window taking focus redraws for real, so each focus change adds one allowed draw; that happened in about 1 of 4 runs on this shared desktop.
- New script steps: `queue`, `open-queue`, `prompt-type`, `prompt-paste`, `prompt-key`, `expect-queued`, `theme`, `expect-idle [N]`. New scripts: `queue.script` (19 checks), `themes.script`.
- **CI** (`.github/workflows/ci.yml`, macOS): builds libghostty-vt at `cec8b92` with Zig 0.17.0 (cached), then clippy `-D warnings` and tests for the four packages. The 5 existing clippy warnings were fixed (the boxed replies buffer is deliberate and allowed).
- Dependabot PRs #1–#3 merged; #4 (checkout v7) needed a rebase.
- Verified: unit tests, fuzz and GPU tests, clippy, all 11 e2e scripts exit 0; screenshots read for the queue bar, the prompt and the Nujabes theme.
- Not tested: real key presses for the new shortcuts (scripts enter past the OS event), IME commit into the prompt, Linux and Windows. Under heavy load (load average 12) one launch took longer than 12 s to start; it passed when the load dropped.

## 2026-11-10: glass chrome, Settings panel, theme files, menu bar

The user asked for easier theme changes, more settings, an easier way to reach the queue, and a look like the current macOS Terminal. Branch `glass-settings`. They chose: glass tab pills drawn in a transparent title bar (not native NSWindow tabs), a native menu bar, a Settings panel, live reload, theme files, an always-visible Queue button, Glass Dark/Light, `auto` appearance, and a classic set of palettes.

- **Themes** (`terminal-core/src/theme.rs`): 10 built-ins in one table. `Theme::parse` reads Ghostty theme files. `Theme.opacity` is the theme's suggested window opacity. Tests check contrast: Catppuccin Latte's published cursor is 2.3:1 and Solarized Light's text is 4.1:1, so the thresholds are 2.2 and 4.0.
- **Config** (`apps/desktop/src/config.rs`, `themes.rs`): 20 keys, colour overrides, theme files in `themes/`, and `theme = auto` with `theme_light`/`theme_dark`. `write_key` changes one line in place and keeps comments. A missing file starts from `TEMPLATE`. The config file and the theme folder reload when the window gains focus (mtime check, no polling).
- **Menu bar** (`menu.rs`, muda 0.21, macOS only): built in `resumed`, and the event loop uses `with_default_menu(false)`. Menu ids are `action:NAME` and `theme:NAME`, and scripts send the same ids. Menu and key events share `dispatch()`, with a 150 ms guard against one press arriving twice. winit's view has no `performKeyEquivalent`, so on macOS the menu gets Cmd keys first.
- **Renderer**: shader kind 3 is an anti-aliased rounded rectangle, filled or as a ring. Overlay views draw `Shape` lists: UI text in the system font (`.SF NS` found through fontdb) or the terminal font. Unchanged shapes do no work, and a glyph-generation change (eviction, zoom) rebuilds them. Also: background alpha, a premultiplied clear alpha, a per-view inset, and font family and line height. Native and WebGPU still differ in 0 of 384,000 pixels.
- **Chrome** (`chrome.rs`, pure layout with unit tests):
  - Title row: title and grid size, `+`, and a Queue pill with a count badge.
  - A second row of tab pills when there are 2+ tabs: close on hover, ⌘N hints.
  - The queue popover lists the waiting commands; notices and the paste question are toasts.
  - Panes get padding and hairline dividers.
  - When the window is translucent, the clear colour is transparent. Otherwise the clear colour and the pane fill stacked, and 0.8 became 0.96.
- **Settings panel** (`settings.rs`, a pure state machine): 11 rows with live preview. Done writes only the changed keys; Cancel restores everything.
- **macOS window**: transparent title bar, full-size content view, hidden title, `with_transparent`, `with_blur`. Metal offers `PostMultiplied`, which sets the layer non-opaque; the shader already writes premultiplied colour.
- **e2e**: 16 scripts, all exit 0. Each gets its own `GLYPHIUM_CONFIG_DIR`. New scripts: `reload`, `appearance`, `menu`, `chrome`, `settings`. New steps: `menu`, `click-chrome`, `expect-prompt`, `open-settings`, `settings-key`, `appearance`, `reload-config`, `write-config`, `write-theme`, `expect-config`, `expect-theme`. `idle.script` still sees 0 draws with the chrome on screen.
- **Verified**: unit tests for core, render (15 GPU), session-host and the desktop app (46); `FUZZ_SEEDS=200`; clippy `-D warnings` on the four CI packages; the native/web pixel check. Screenshots were read by eye, composited over a sample wallpaper because the captures carry alpha.
- **Not tested**:
  - Real OS input. Synthetic clicks and keys need Accessibility permission, and a real window capture needs Screen Recording; this terminal has neither. So these are untested: clicks in the native title bar strip (AppKit could take them for window drags), menu shortcuts in place of the key path, the real blur behind the window, and the menu bar's look.
  - Linux and Windows (no menu bar there; chrome opaque).
  - IME into the Settings panel.
- **Demo commands ran for real.** While taking README shots, two demo commands (`npm run build`, `git push`) queued during a `sleep` ran in `$HOME` and failed harmlessly. The demo scripts now use a scratch `HOME` and clear the queue before it can run.

## 2026-11-22: command assistant, shells, Extras, cheatsheet

The user asked for four projects to be folded in: zsh-users/zsh, 0nn0/terminal-mac-cheatsheet, k4m4/terminals-are-sexy and oh-my-fish. They also wanted a feature where a plain-English sentence or a broken command becomes a corrected command that runs after confirmation, possibly using a small System 1 model such as jaredpalmer/kev-0.8b. Glyphium stays MIT. Branch `assist-shells`.

They chose: an Ask popover plus a command-not-found hook; a shell picker plus an install helper (Extras menu); TabShell-style recipes before the model.

- **`assist.rs`** (pure, unit-tested):
  - The same rules as TabShell's `src/assist-core.js`: recipes (install brew/omf/omz/Fisher/Extras per package manager, update, switch shell), Damerau typo fixes for commands and the subcommands of git/brew/apt/npm/docker/pip/cargo (left alone when the word is on `PATH`), the chat messages with four worked examples, the reply parser (placeholder `/path/to/dir` becomes `.`), danger warnings, and the OSC 7777 scanner (split chunks, BEL or ST).
  - It also holds the Extras list (terminals-are-sexy picks), the model list (pinned HF revisions) and the cheatsheet.
- **`assist_model.rs`**:
  - Runs llama-cpp-2 0.1.161 (default-features off, feature `assist-model`, on by default) on one worker thread, CPU only (`n_gpu_layers 0`), with greedy decoding of at most 80 tokens. llama.cpp still starts its Metal backend on macOS and prints shader-compile lines to stderr.
  - Downloads with `curl -fsSL --retry 3` into `models/*.part`, reports progress by file size, and checks the size before renaming.
  - `GLYPHIUM_ASSIST_STUB=<reply>` replaces the model for tests.
- **`shell_integration.rs`**: writes `shell/` in the settings folder at start-up.
  - zsh: `ZDOTDIR=shell/zsh`, whose `.zshenv` restores the user's ZDOTDIR (or unsets it), sources their `.zshenv`, then defines `command_not_found_handler` if none exists.
  - fish: `XDG_DATA_DIRS` gets `shell/fish-data` in front; a vendor_conf.d file restores it and wraps `fish_command_not_found`.
  - bash: `glyphium.bash` to source by hand, since bash 3.2 has no hook.
  - Only applied when the program is zsh or fish.
- **UI**:
  - `Prompt.ask` turns the queue popover into the assistant: Typing, Thinking, Confirm (editable, warnings in red), Offer (download), Downloading (progress bar), Message.
  - Enter on Confirm goes through `queue_command`.
  - Cmd+K and Shell › Ask…; Extras menu (`extra:NAME` ids); Help › Cheatsheet (Cmd+/, `chrome::cheatsheet_panel`, any key or click closes).
  - Settings row **Shell for new tabs** (`shell` key); `session_profile()` builds each pane's command and environment.
- **Config**: `shell`, `assist_hook`, `assist_model`.
- **e2e**: `run.sh` reads `# shell: zsh` (zsh with HOME = the test's settings folder, empty `.zshrc`) and `# assist-stub:`. New scripts:
  - `assist.script` (16 checks): hook typo fix and run, install brew, stubbed model plus edit plus run, Extras, cheatsheet.
  - `assist-offer.script` (4 checks): download offer, recipe without a model.
  - New steps: `open-ask`, `expect-ask STEP`, `expect-prompt-text`, `expect-cheatsheet`.
- **Verified**:
  - 69 unit tests (plus the ignored real-model test), including a real zsh run of the hook through `script(1)`.
  - Clippy `-D warnings` with and without default features.
  - All 18 e2e scripts exit 0.
  - The ignored `real_model_answers` test with the downloaded nl2bash GGUF: `du -sh .`, `find . -type f -size +100M`, `pbcopy < file.txt`, 1.0 s for all three, including load.
  - A manual real-window run downloaded the 531 MB model from Hugging Face through the Offer step and then answered `du -sh .`.
  - The user's real setup: no `-e`, the real `HOME` and `~/.zshrc`, and `SHELL` unset, as a Finder launch may be. ZDOTDIR came back empty and `gti stauts` opened `git status`. The shell comes from `session_host::default_shell()`, which tries `$SHELL` and then the passwd entry.
- **Not tested**:
  - Real key presses for Cmd+K and Cmd+/, and real menu clicks.
  - fish inside Glyphium, since fish isn't installed on this Mac. The hook file itself was run in fish 4.2 (TabShell's Ubuntu image, with TabShell's own hook removed): it printed one OSC 7777 sequence, then fish's usual message, and put `XDG_DATA_DIRS` back.
  - Linux, Windows and the Flatpak (which now has `--share=network` for the download).
  - CI's first build of llama.cpp.

## 2026-12-22: find, close question, folders, mouse and links

Branch `daily-driver`. The user chose all four.

- **Find** (`terminal-core/src/search.rs`, `Find` in `main.rs`): wraps Ghostty's `ghostty_search_*`. The current match is the terminal's selection. Other matches get a tinted background in `sync_panes`, and their rows are re-read on the next frame.
  - The blocking `ghostty_search_run` took 2 ms on 10,000 lines, 34 ms on 100,000 and over 7 s on 1,000,000 with a match on every line. So `find_refresh` works in small steps, and the app gives it 8 ms per frame. The caller owns the clock, since the core has none.
  - One feed still copies the list of matches: about 30 ms with 300,000 matches.
- **Close question** (`ask_close`): busy means `shell_idle() == Some(false)`, queued commands, or a program started with `-e`. Enter confirms. A second Cmd+Q asks again, since a held key repeats. A macOS logout or shutdown does not go through it.
- **Folders**: `Session::cwd()` reads the shell process's folder (`proc_pidinfo`, `/proc/PID/cwd`), so no shell setup is needed.
- **Mouse**: `url_at`, `select_line`, `wheel_sends_arrows` (mode 1007), dropped files through `paste`.
- **Fixed**: warning toasts were measured in regular weight and drawn bold, so the text ran past the pill.
- **e2e**: new scripts `find`, `close-guard`, `cwd`, `links`, and a wheel check in `programs`. All 22 exit 0; `idle` still draws 0 frames.
- **Not tested**: real key presses, menu clicks and Finder drops, since scripts enter past the OS event. Linux code for `cwd` and the program name is only compiled in CI.
