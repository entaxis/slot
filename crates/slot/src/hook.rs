//! `slot hook claude-pre-tool-use`: a Claude Code `PreToolUse` hook for the
//! Bash tool that refuses a command which compiles or runs tests outside the
//! shared build pool, and tells the agent the `slot` command to run instead.
//!
//! [`verdict`] is pure: it splits the command line into simple commands and
//! checks each. [`run`] is the hook around it: one event on stdin; exit 0 to
//! allow; exit 2 with the advice on stderr to refuse; exit 0 on anything it
//! cannot read, so a broken hook never blocks work.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// What the hook decided about one command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing in it needs the pool, or it already goes through slot.
    Allow,
    /// A simple command that should run through slot, and the advice.
    Refuse(String),
}

/// What the environment tells the hook.
#[derive(Debug, Clone, Default)]
pub struct Env {
    /// `cargo` already goes through slot (the PATH shim is installed).
    pub cargo_shim: bool,
    /// `go` already goes through slot.
    pub go_shim: bool,
    /// `ignite` already goes through slot.
    pub ignite_shim: bool,
}

impl Env {
    /// Reads the shim state: a shim on `PATH`, or installed under
    /// `~/.local/share/slot/shims` (agent shells put that first on `PATH`;
    /// the hook's own environment may not have it).
    pub fn detect() -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let path = std::env::var_os("PATH").unwrap_or_default();
        let shim = |tool: &str| {
            if let Some(h) = &home
                && h.join(".local/share/slot/shims").join(tool).exists()
            {
                return true;
            }
            std::env::split_paths(&path)
                .map(|d| d.join(tool))
                .find(|p| p.is_file())
                .is_some_and(|p| is_shim(&p))
        };
        Self {
            cargo_shim: shim("cargo"),
            go_shim: shim("go"),
            ignite_shim: shim("ignite"),
        }
    }
}

fn is_shim(p: &Path) -> bool {
    p.parent().is_some_and(|d| d.ends_with("slot/shims"))
        || std::fs::read_link(p)
            .ok()
            .and_then(|t| t.file_name().map(|n| n == "slot-shim"))
            .unwrap_or(false)
}

/// The hook: read one `PreToolUse` event on stdin and answer it.
pub fn run() -> ExitCode {
    let mode = std::env::var("SLOT_HOOK").unwrap_or_default();
    if mode == "off" || std::env::var_os("SLOT_JOB").is_some_and(|v| !v.is_empty()) {
        return ExitCode::SUCCESS;
    }
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return ExitCode::SUCCESS;
    }
    let Ok(event) = serde_json::from_str::<serde_json::Value>(&input) else {
        return ExitCode::SUCCESS;
    };
    if event.get("tool_name").and_then(|v| v.as_str()) != Some("Bash") {
        return ExitCode::SUCCESS;
    }
    let Some(command) = event
        .pointer("/tool_input/command")
        .and_then(|v| v.as_str())
    else {
        return ExitCode::SUCCESS;
    };
    let env = Env::detect();
    match std::panic::catch_unwind(|| verdict(command, &env)) {
        Ok(Verdict::Refuse(advice)) if mode == "warn" => {
            let out = serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "additionalContext": advice,
                }
            });
            println!("{out}");
            ExitCode::SUCCESS
        }
        Ok(Verdict::Refuse(advice)) => {
            eprintln!("{advice}");
            ExitCode::from(2)
        }
        _ => ExitCode::SUCCESS,
    }
}

/// Decide one command line.
pub fn verdict(command: &str, env: &Env) -> Verdict {
    check_script(command, env, 0)
}

fn check_script(script: &str, env: &Env, depth: usize) -> Verdict {
    for command in commands(script) {
        if let v @ Verdict::Refuse(_) = check_command(&command, env, depth) {
            return v;
        }
    }
    Verdict::Allow
}

fn base(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn is_assignment(w: &str) -> bool {
    match w.split_once('=') {
        Some((k, _)) => {
            !k.is_empty()
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !k.starts_with(|c: char| c.is_ascii_digit())
        }
        None => false,
    }
}

/// Shell keywords that stand in front of a command (`if ! x; then y; fi`,
/// `while x; do y; done`, `{ x; }`).
const KEYWORDS: &[&str] = &[
    "if", "then", "elif", "else", "while", "until", "do", "!", "{",
];

/// A shell's flag cluster that ends in `c` (`-c`, `-lc`, `-euc`): the next
/// word is a script.
/// Marks a task runner whose own steps call `slot` and so become pool jobs one by one: the hook
/// lets it run outside the pool, with no time cap on the whole run, and the shims stay on, so a
/// step that compiles without `slot` still goes to the pool.
const ORCHESTRATOR: &str = "SLOT_ORCHESTRATOR=1";

/// The programs [`ORCHESTRATOR`] admits: runners of steps, not compilers or test runners.
const ORCHESTRATORS: &[&str] = &["task", "make", "just", "sh", "bash", "zsh", "dash"];

fn takes_script(flag: &str) -> bool {
    flag.starts_with('-') && !flag.starts_with("--") && flag.ends_with('c')
}

fn check_command(command: &Command, env: &Env, depth: usize) -> Verdict {
    let words = &command.words;
    let mut i = 0;
    let mut shim_off = false;
    let mut orchestrator = false;
    // Leading keywords, assignments and wrappers that run the rest of the line.
    loop {
        let Some(w) = words.get(i) else {
            return Verdict::Allow;
        };
        if KEYWORDS.contains(&w.as_str()) {
            i += 1;
            continue;
        }
        if is_assignment(w) {
            if w == "SLOT_SHIM_OFF=1" {
                shim_off = true;
            }
            if w == ORCHESTRATOR {
                orchestrator = true;
            }
            i += 1;
            continue;
        }
        match base(w) {
            "env" => {
                i += 1;
                while words
                    .get(i)
                    .is_some_and(|a| a.starts_with('-') || is_assignment(a))
                {
                    if words[i] == "SLOT_SHIM_OFF=1" {
                        shim_off = true;
                    }
                    if words[i] == ORCHESTRATOR {
                        orchestrator = true;
                    }
                    let takes = matches!(words[i].as_str(), "-u" | "--unset" | "-C" | "--chdir");
                    i += if takes { 2 } else { 1 };
                }
            }
            "time" | "nohup" | "command" | "exec" => i += 1,
            "nice" | "ionice" => {
                i += 1;
                while words.get(i).is_some_and(|a| a.starts_with('-')) {
                    let takes = matches!(words[i].as_str(), "-n" | "-c" | "--adjustment");
                    i += if takes { 2 } else { 1 };
                }
            }
            "timeout" => {
                i += 1;
                while words.get(i).is_some_and(|a| a.starts_with('-')) {
                    let takes =
                        matches!(words[i].as_str(), "-k" | "--kill-after" | "-s" | "--signal");
                    i += if takes { 2 } else { 1 };
                }
                i += 1;
            }
            _ => break,
        }
    }
    if shim_off {
        return Verdict::Allow;
    }
    let cmd = &words[i..];
    let prog = base(&cmd[0]);
    if orchestrator && ORCHESTRATORS.contains(&prog) {
        return Verdict::Allow;
    }
    let args = &cmd[1..];
    let line = command.raw[i..].join(" ");
    // A tool named by its path does not pass the PATH shim.
    let by_path = cmd[0].contains('/');
    // `slot …` itself falls through to Allow.
    match prog {
        "bash" | "sh" | "zsh" | "dash" if depth < 3 => {
            match args.iter().position(|a| takes_script(a)) {
                Some(p) => args
                    .get(p + 1)
                    .map_or(Verdict::Allow, |s| check_script(s, env, depth + 1)),
                None => Verdict::Allow,
            }
        }
        "eval" if depth < 3 => check_script(&args.join(" "), env, depth + 1),
        "cargo" if !env.cargo_shim || by_path => match cargo_sub(args) {
            Some("run" | "r") => refuse_cargo_run(&command.raw[i..], args),
            Some(sub) if CARGO_BUILD.contains(&sub) => refuse(&line, None),
            _ => Verdict::Allow,
        },
        "go" if !env.go_shim || by_path => match args.first().map(String::as_str) {
            Some("build" | "test" | "vet" | "install") => refuse(&line, None),
            _ => Verdict::Allow,
        },
        "ignite" if !env.ignite_shim || by_path => match first_word(args) {
            Some("build" | "test" | "conformance") => refuse(&line, None),
            _ => Verdict::Allow,
        },
        "zig" | "zig.sh" => zig(args, &line),
        "mvn" | "mvnw" | "gradle" | "gradlew" => {
            if !watches_or_prints(args)
                && targets(args, &["-f", "--file", "-p", "--project-dir", "-pl", "-D"])
                    .any(|t| is_build_target(t) || matches!(t, "package" | "assemble"))
            {
                refuse(&line, None)
            } else {
                Verdict::Allow
            }
        }
        "pytest" | "py.test" if !watches_or_prints(args) => refuse(&line, None),
        p if p.starts_with("python") => match args {
            [m, t, ..] if m == "-m" && t == "pytest" && !watches_or_prints(args) => {
                refuse(&line, None)
            }
            _ => Verdict::Allow,
        },
        "npx" | "bunx" => match first_word(args) {
            Some(r) => runner(r, args, &line),
            None => Verdict::Allow,
        },
        "yarn" | "pnpm" | "npm" => package_manager(prog, args, &line),
        "node" => node(args, &line),
        "playwright" | "vitest" | "jest" | "tsc" | "vue-tsc" | "eslint" => {
            runner(&cmd[0], args, &line)
        }
        "make" | "gmake" => {
            const QUIET: &[&str] = &[
                "-n",
                "--dry-run",
                "-q",
                "--question",
                "-p",
                "-v",
                "--version",
                "--help",
                "-h",
            ];
            if args.iter().any(|a| QUIET.contains(&a.as_str())) {
                Verdict::Allow
            } else if args.iter().any(|a| a.starts_with("-j"))
                || targets(args, &["-C", "-f", "--directory", "--file", "-I"]).any(is_build_target)
            {
                refuse(&line, None)
            } else {
                Verdict::Allow
            }
        }
        "task" => {
            const QUIET: &[&str] = &[
                "--list",
                "-l",
                "--list-all",
                "-a",
                "--help",
                "-h",
                "--version",
                "--summary",
                "--init",
                "-i",
                "--dry",
                "-n",
            ];
            if args.iter().any(|a| QUIET.contains(&a.as_str())) {
                Verdict::Allow
            } else if targets(args, &["-d", "--dir", "-t", "--taskfile", "-o", "--output"])
                .any(is_build_target)
            {
                refuse(&line, None)
            } else {
                Verdict::Allow
            }
        }
        _ => Verdict::Allow,
    }
}

/// The target names of a `make` or `task` call: words that are not flags,
/// flag values or assignments.
fn targets<'a>(args: &'a [String], valued: &'a [&str]) -> impl Iterator<Item = &'a str> {
    let mut skip = false;
    args.iter().filter_map(move |a| {
        if std::mem::take(&mut skip) {
            return None;
        }
        if valued.contains(&a.as_str()) {
            skip = true;
            return None;
        }
        (!a.starts_with('-') && !is_assignment(a)).then_some(a.as_str())
    })
}

/// Words of a target name that mean it compiles or runs tests.
const BUILD_WORDS: &[&str] = &[
    "all",
    "bench",
    "build",
    "check",
    "ci",
    "clippy",
    "compile",
    "cov",
    "coverage",
    "e2e",
    "gate",
    "generate",
    "install",
    "lint",
    "nextest",
    "test",
    "tests",
    "typecheck",
    "verify",
];

/// Words of a target name that mean it starts something long-running or
/// talks to another system; those are never sent to the pool.
const OTHER_WORDS: &[&str] = &[
    "deploy", "dev", "down", "logs", "merge", "push", "serve", "server", "shell", "start", "up",
    "watch",
];

/// Whether a `make` or `task` target compiles or runs tests, judged by the
/// words of its name (`ux:check`, `test-xtask`, `build_all`).
fn is_build_target(name: &str) -> bool {
    let words: Vec<String> = name
        .split([':', '-', '_', '.', '/'])
        .map(str::to_ascii_lowercase)
        .collect();
    words.iter().any(|w| BUILD_WORDS.contains(&w.as_str()))
        && !words.iter().any(|w| OTHER_WORDS.contains(&w.as_str()))
}

const CARGO_BUILD: &[&str] = &[
    "build", "b", "check", "c", "test", "t", "clippy", "doc", "d", "bench", "nextest", "install",
    "rustc", "llvm-cov", "miri",
];

/// cargo's subcommand: the first word that is not a global flag or its value.
pub(crate) fn cargo_sub(args: &[String]) -> Option<&str> {
    cargo_sub_at(args).map(|k| args[k].as_str())
}

/// The index in `args` of cargo's subcommand ([`cargo_sub`]).
fn cargo_sub_at(args: &[String]) -> Option<usize> {
    let mut skip = false;
    for (k, a) in args.iter().enumerate() {
        if skip {
            skip = false;
            continue;
        }
        match a.as_str() {
            "--color" | "--config" | "-Z" | "-C" | "--manifest-path" => skip = true,
            s if s.starts_with('+') || s.starts_with('-') => {}
            _ => return Some(k),
        }
    }
    None
}

fn first_word(args: &[String]) -> Option<&str> {
    args.iter()
        .map(String::as_str)
        .find(|a| !a.starts_with('-'))
}

fn package_manager(prog: &str, args: &[String], line: &str) -> Verdict {
    let mut it = args
        .iter()
        .map(String::as_str)
        .filter(|a| !a.starts_with('-'));
    let Some(first) = it.next() else {
        return Verdict::Allow;
    };
    match first {
        "test" | "t" => refuse(line, None),
        "run" | "run-script" => match it.next() {
            Some("test") => refuse(line, None),
            Some(r) => runner(r, args, line),
            None => Verdict::Allow,
        },
        "exec" | "dlx" | "x" => match it.next() {
            Some(r) => runner(r, args, line),
            None => Verdict::Allow,
        },
        r if prog != "npm" => runner(r, args, line),
        _ => Verdict::Allow,
    }
}

/// Words of a package.json script name that mean it compiles or runs tests.
/// Narrower than [`BUILD_WORDS`]: `install`, `ci`, `all` and `generate` are
/// package-manager commands or code generators there.
const SCRIPT_WORDS: &[&str] = &[
    "bench",
    "build",
    "check",
    "compile",
    "cov",
    "coverage",
    "e2e",
    "gate",
    "lint",
    "test",
    "tests",
    "typecheck",
    "verify",
];

/// Whether a package.json script, or the subcommand of a repository's node
/// script, compiles or runs tests (`build`, `test:unit`, `ux:gate`), judged
/// by its words; never one that starts a server or a watcher.
fn is_build_script(name: &str) -> bool {
    let words: Vec<String> = name
        .split([':', '-', '_', '.', '/'])
        .map(str::to_ascii_lowercase)
        .collect();
    words.iter().any(|w| SCRIPT_WORDS.contains(&w.as_str()))
        && !words.iter().any(|w| OTHER_WORDS.contains(&w.as_str()))
}

/// Flags that make a tool watch, serve or only print something.
fn watches_or_prints(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--watch" | "-w" | "--help" | "-h" | "--version" | "-v" | "-V" | "--list" | "serve"
        )
    })
}

/// `zig build`, `zig test`, `zig build-exe|lib|obj`, also behind a
/// repository's `zig.sh` wrapper; a `zig build run` step starts the program.
fn zig(args: &[String], line: &str) -> Verdict {
    match first_word(args) {
        Some("build") if !args.iter().any(|a| a == "run") => refuse(line, None),
        Some("test" | "build-exe" | "build-lib" | "build-obj") => refuse(line, None),
        _ => Verdict::Allow,
    }
}

/// `node --test`, a runner under `node_modules/`, or a repository script
/// called with a build or test subcommand (`node tools/ux.mjs gate`).
fn node(args: &[String], line: &str) -> Verdict {
    if args.iter().any(|a| a == "--test") {
        return refuse(line, None);
    }
    let Some(script) = first_word(args) else {
        return Verdict::Allow;
    };
    if script.contains("node_modules/") {
        return runner(script, args, line);
    }
    let rest = args
        .iter()
        .skip_while(|a| a.as_str() != script)
        .skip(1)
        .filter(|a| !a.starts_with('-') && !a.contains(['=', '/', '.', '$']));
    if !watches_or_prints(args) && rest.take(2).any(|a| is_build_script(a)) {
        return refuse(line, None);
    }
    Verdict::Allow
}

/// A JavaScript test runner, compiler or linter word (`vitest`,
/// `node_modules/.bin/jest`, `tsc`), or a package.json script name.
fn runner(word: &str, args: &[String], line: &str) -> Verdict {
    let flag = match base(word) {
        "playwright" if args.iter().any(|a| a == "test") => "--workers=2",
        "vitest" | "jest" => "--maxWorkers=4",
        "tsc" | "vue-tsc" | "eslint" if !watches_or_prints(args) => return refuse(line, None),
        "vite" | "docusaurus" | "webpack" | "next" | "nuxt" | "astro" | "rollup" | "esbuild"
            if args.iter().any(|a| a == "build") =>
        {
            return refuse(line, None);
        }
        "playwright" | "tsc" | "vue-tsc" | "eslint" | "vite" | "docusaurus" | "webpack"
        | "next" | "nuxt" | "astro" | "rollup" | "esbuild" => {
            return Verdict::Allow;
        }
        w if !word.contains('/') && is_build_script(w) && !watches_or_prints(args) => {
            return refuse(line, None);
        }
        _ => return Verdict::Allow,
    };
    let has_flag = args.iter().any(|a| {
        let k = a.split('=').next().unwrap_or(a);
        matches!(k, "--workers" | "-j" | "--maxWorkers" | "--max-workers")
    });
    refuse(line, (!has_flag).then_some(flag))
}

fn refuse(line: &str, add_flag: Option<&str>) -> Verdict {
    let mut cmd = format!("slot {line}");
    if let Some(f) = add_flag {
        cmd.push(' ');
        cmd.push_str(f);
    }
    if cmd.chars().count() > 160 {
        cmd = cmd.chars().take(159).collect::<String>() + "…";
    }
    let short = if line.chars().count() > 60 {
        line.chars().take(59).collect::<String>() + "…"
    } else {
        line.to_string()
    };
    Verdict::Refuse(format!(
        "slot: `{short}` compiles or runs tests outside the shared build pool. Run `{cmd}` instead{}.",
        if add_flag.is_some() {
            " (the job holds one slot per worker, so name the worker count)"
        } else {
            ""
        }
    ))
}

/// `cargo run`: build the same target through slot, then run the binary,
/// so no slot is held while the program runs. `raw` is the command as
/// written (`cargo` first), `args` its words after `cargo`; the program's
/// own arguments after `--` are left out of the build.
fn refuse_cargo_run(raw: &[String], args: &[String]) -> Verdict {
    let sub = cargo_sub_at(args);
    let mut build = vec![raw[0].as_str()];
    for (k, w) in raw.iter().skip(1).enumerate() {
        if args.get(k).is_some_and(|a| a == "--") {
            break;
        }
        build.push(if Some(k) == sub { "build" } else { w });
    }
    let build = build.join(" ");
    let line = raw.join(" ");
    let short = if line.chars().count() > 60 {
        line.chars().take(59).collect::<String>() + "…"
    } else {
        line
    };
    Verdict::Refuse(format!(
        "slot: `{short}` compiles outside the shared build pool. Run `slot {build}`, then run the binary from target/ (`slot cargo run …` would hold a slot while the program runs)."
    ))
}

/// One simple command: its words after quote removal, and the same words as
/// they were written, for the advice.
#[derive(Debug, Default)]
struct Command {
    words: Vec<String>,
    raw: Vec<String>,
}

/// Splits a shell command line into simple commands (lists of words), on
/// `;`, `&`, `&&`, `|`, `||`, newlines and parentheses. Quotes and
/// backslashes are honoured; heredoc bodies and comments are dropped.
/// Command substitutions inside double quotes are not examined.
pub fn simple_commands(src: &str) -> Vec<Vec<String>> {
    commands(src).into_iter().map(|c| c.words).collect()
}

fn commands(src: &str) -> Vec<Command> {
    let mut out: Vec<Command> = Vec::new();
    let mut cmd = Command::default();
    let mut word = String::new();
    let mut start: Option<usize> = None;
    let mut heredocs: Vec<String> = Vec::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    let flush_word =
        |word: &mut String, start: &mut Option<usize>, cmd: &mut Command, end: usize| {
            if let Some(s) = start.take() {
                cmd.words.push(std::mem::take(word));
                cmd.raw
                    .push(chars[s..end.min(chars.len())].iter().collect());
            }
        };
    // The digits of `2>&1` or `0<in` name a file descriptor; they are not a word.
    let drop_descriptor = |word: &mut String, start: &mut Option<usize>, end: usize| {
        if start.is_some_and(|s| chars[s..end].iter().all(char::is_ascii_digit)) {
            word.clear();
            *start = None;
        }
    };
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' => {
                start.get_or_insert(i);
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i]);
                    i += 1;
                }
            }
            '"' => {
                start.get_or_insert(i);
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 1;
                    }
                    word.push(chars[i]);
                    i += 1;
                }
            }
            '\\' => {
                if i + 1 < chars.len() && chars[i + 1] != '\n' {
                    word.push(chars[i + 1]);
                    start.get_or_insert(i);
                }
                i += 1;
            }
            '#' if start.is_none() => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '<' if chars.get(i + 1) == Some(&'<') && chars.get(i + 2) != Some(&'<') => {
                drop_descriptor(&mut word, &mut start, i);
                flush_word(&mut word, &mut start, &mut cmd, i);
                i += 2;
                if chars.get(i) == Some(&'-') {
                    i += 1;
                }
                while chars.get(i).is_some_and(|c| *c == ' ' || *c == '\t') {
                    i += 1;
                }
                let mut delim = String::new();
                while let Some(&d) = chars.get(i) {
                    if d.is_whitespace() || ";&|()<>".contains(d) {
                        break;
                    }
                    if d != '\'' && d != '"' && d != '\\' {
                        delim.push(d);
                    }
                    i += 1;
                }
                if !delim.is_empty() {
                    heredocs.push(delim);
                }
                continue;
            }
            '\n' => {
                flush_word(&mut word, &mut start, &mut cmd, i);
                if !cmd.words.is_empty() {
                    out.push(std::mem::take(&mut cmd));
                }
                i += 1;
                // Skip heredoc bodies that start on the next line.
                for delim in std::mem::take(&mut heredocs) {
                    while i < chars.len() {
                        let end = chars[i..]
                            .iter()
                            .position(|c| *c == '\n')
                            .map_or(chars.len(), |p| i + p);
                        let line: String = chars[i..end].iter().collect();
                        i = (end + 1).min(chars.len());
                        if line.trim() == delim {
                            break;
                        }
                    }
                }
                continue;
            }
            ';' | '&' | '|' | '(' | ')' => {
                flush_word(&mut word, &mut start, &mut cmd, i);
                if !cmd.words.is_empty() {
                    out.push(std::mem::take(&mut cmd));
                }
            }
            '<' | '>' => {
                // A redirection ends the word; its target is not a command word.
                drop_descriptor(&mut word, &mut start, i);
                flush_word(&mut word, &mut start, &mut cmd, i);
                while chars
                    .get(i + 1)
                    .is_some_and(|c| *c == '>' || *c == '&' || *c == '<')
                {
                    i += 1;
                }
                i += 1;
                while chars.get(i).is_some_and(|c| *c == ' ' || *c == '\t') {
                    i += 1;
                }
                while chars
                    .get(i)
                    .is_some_and(|c| !c.is_whitespace() && !";&|()".contains(*c))
                {
                    i += 1;
                }
                continue;
            }
            c if c.is_whitespace() => flush_word(&mut word, &mut start, &mut cmd, i),
            c => {
                word.push(c);
                start.get_or_insert(i);
            }
        }
        i += 1;
    }
    flush_word(&mut word, &mut start, &mut cmd, i);
    if !cmd.words.is_empty() {
        out.push(cmd);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare() -> Env {
        Env::default()
    }

    fn shimmed() -> Env {
        Env {
            cargo_shim: true,
            go_shim: true,
            ignite_shim: true,
        }
    }

    #[test]
    fn refuses_the_other_toolchains_outside_the_pool() {
        for cmd in [
            "ignite build x.ignite --release",
            "~/.local/bin/ignite test a.ignite --target all",
            "ignite conformance a.ignite",
            "zig build -Doptimize=ReleaseSafe",
            "scripts/zig.sh build test",
            "./scripts/zig.sh test src/main.zig",
            "zig build-exe main.zig",
            "pytest -q tests",
            "python3 -m pytest -x",
            "mvn -q clean package",
            "./mvnw verify -pl core",
            "./gradlew test",
            "gradle assemble",
            "npx tsc -p tsconfig.json --noEmit",
            "pnpm exec vue-tsc --noEmit",
            "npx eslint .",
            "yarn typecheck",
            "pnpm build",
            "npm run build",
            "pnpm run test:unit",
            "pnpm lint",
            "npx vite build",
            "npx docusaurus build",
            "node --test tests/",
            "node tools/ux/ux.mjs gate",
            "node scripts/run.mjs check --strict",
        ] {
            assert!(refused(cmd, &bare()), "should refuse: {cmd}");
        }
        for cmd in [
            "ignite check a.ignite",
            "ignite emit a.ignite",
            "ignite run a.ignite --clock manual",
            "ignite host --state s",
            "ignite --version",
            "zig fmt src",
            "zig version",
            "scripts/zig.sh fetch",
            "zig build run",
            "python3 -m http.server 8000",
            "mvn spring-boot:run",
            "mvn dependency:tree",
            "./gradlew tasks",
            "./gradlew --version",
            "python3 scripts/report.py",
            "npx tsc --watch",
            "npx tsc --version",
            "pnpm dev",
            "pnpm build --watch",
            "pnpm run test:watch",
            "pnpm add -D vitest",
            "pnpm generate",
            "yarn",
            "npx vite",
            "npx docusaurus start",
            "node server.js",
            "node scripts/build-report.mjs --port 3000 serve",
            "node -e 'console.log(1)'",
            "node tools/ux/ux.mjs serve",
            "node recount.mjs ../../review-coverage/out.txt",
            "node lib/seed.mjs $WK seed-test.tsv",
            "node suite.mjs build/review/probe.json",
            "python3 -m pytest --version",
        ] {
            assert_eq!(verdict(cmd, &bare()), Verdict::Allow, "should allow: {cmd}");
        }
        assert_eq!(
            verdict("ignite test a.ignite", &shimmed()),
            Verdict::Allow,
            "the shim covers ignite"
        );
    }

    fn refused(cmd: &str, env: &Env) -> bool {
        matches!(verdict(cmd, env), Verdict::Refuse(_))
    }

    #[test]
    fn an_orchestrator_runs_outside_the_pool_and_its_steps_inside() {
        for cmd in [
            "SLOT_ORCHESTRATOR=1 task gate-sharded",
            "env SLOT_ORCHESTRATOR=1 task gate-sharded",
            "SLOT_ORCHESTRATOR=1 make check",
            "SLOT_ORCHESTRATOR=1 sh scripts/gate-sharded.sh",
        ] {
            assert_eq!(verdict(cmd, &bare()), Verdict::Allow, "should allow: {cmd}");
        }
        for cmd in [
            "SLOT_ORCHESTRATOR=1 cargo build",
            "SLOT_ORCHESTRATOR=1 go test ./...",
            "SLOT_ORCHESTRATOR=1 npx vitest run",
            "SLOT_ORCHESTRATOR=0 task gate-sharded",
            "task gate-sharded",
        ] {
            assert!(refused(cmd, &bare()), "should refuse: {cmd}");
        }
    }

    #[test]
    fn refuses_builds_outside_the_pool() {
        for cmd in [
            "cargo build",
            "cargo test -p foo -- --nocapture",
            "cargo +nightly --locked clippy --all-targets",
            "CARGO_INCREMENTAL=0 cargo t",
            "cd crates/x && cargo nextest run",
            "env RUST_LOG=debug cargo test",
            "time cargo build --release",
            "nice -n 10 cargo check",
            "timeout 600 cargo test",
            "go test ./...",
            "go vet ./... | tee out.txt",
            "npx playwright test --project=chromium",
            "npx vitest run a.test.ts",
            "yarn vitest run",
            "pnpm exec jest",
            "pnpm vitest",
            "bunx vitest",
            "node_modules/.bin/playwright test",
            "./node_modules/.bin/vitest run",
            "node node_modules/.bin/jest",
            "npm test",
            "npm run test",
            "yarn test",
            "pnpm test",
            "make -j8",
            "make all",
            "make -C sub test",
            "task check",
            "task ux:check",
            "task -d crates/x test",
            "task test-xtask",
            "task generate:observe",
            "task build_all",
            "bash -c 'cargo build'",
            "sh -c \"npx vitest run\"",
            "echo start; cargo build 2>&1 | tail -3",
            "(cd ui && npx vitest run)",
            "git pull && cargo test",
        ] {
            assert!(refused(cmd, &bare()), "should refuse: {cmd}");
        }
    }

    #[test]
    fn allows_everything_else() {
        for cmd in [
            "git commit -m \"cargo test\"",
            "git commit -m 'make all && cargo build'",
            "echo make",
            "echo cargo build",
            "cat Makefile",
            "grep vitest package.json",
            "rg 'npx playwright test' docs",
            "slot task check",
            "slot cargo test -p foo",
            "SLOT_SHIM_OFF=1 cargo build",
            "env SLOT_SHIM_OFF=1 go test ./...",
            "cargo --version",
            "cargo fmt --all",
            "cargo metadata --format-version 1",
            "go version",
            "go mod tidy",
            "go run ./cmd/x",
            "npx prettier --check .",
            "yarn install",
            "pnpm install --frozen-lockfile",
            "npm ci",
            "npx playwright install chromium",
            "make",
            "make -n all",
            "make --version",
            "task",
            "task --list",
            "task -l",
            "task deploy:dev",
            "task local:up",
            "task wave:watch",
            "task deploy:check",
            "task stats",
            "task -d check render",
            "make deploy",
            "make -C test clean",
            "ls -la # cargo build",
            "cat > script.sh <<'EOF'\ncargo build\nnpx vitest run\nEOF\nchmod +x script.sh",
            "python3 -c 'import os'",
            "",
        ] {
            assert_eq!(verdict(cmd, &bare()), Verdict::Allow, "should allow: {cmd}");
        }
    }

    /// `cargo run` and `cargo rustc` compile before anything else.
    #[test]
    fn refuses_cargo_run_and_rustc_outside_the_pool() {
        for cmd in [
            "cargo run -- --help",
            "cargo run --release --bin x",
            "cargo r -p x",
            "cargo +nightly run --bin x -- serve",
            "cargo rustc --release --lib -- -C target-cpu=native",
        ] {
            assert!(refused(cmd, &bare()), "should refuse: {cmd}");
        }
    }

    /// The advice for `cargo run` builds the same target and runs the
    /// binary afterwards, so no slot is held while the program runs.
    #[test]
    fn cargo_run_is_advised_as_a_build_and_then_the_binary() {
        let Verdict::Refuse(m) = verdict("cargo run --release --bin x -- serve --port 1", &bare())
        else {
            panic!("allowed")
        };
        assert!(m.contains("`slot cargo build --release --bin x`"), "{m}");
        assert!(m.contains("then run the binary"), "{m}");
        let run = &m[m.find("Run `").unwrap()..];
        assert!(
            !run[..run.find(", then").unwrap()].contains("serve"),
            "the program's arguments are not built: {m}"
        );
    }

    /// A cargo, go or ignite named by its path does not pass the PATH shim:
    /// refused even where the shim is installed.
    #[test]
    fn a_tool_named_by_its_path_skips_the_shim_and_is_refused() {
        for cmd in [
            "~/.cargo/bin/cargo rustc --release --lib",
            "/usr/bin/cargo build",
            "$HOME/.cargo/bin/cargo run --release --bin x",
            "/usr/local/go/bin/go test ./...",
        ] {
            assert!(refused(cmd, &shimmed()), "should refuse: {cmd}");
        }
        for cmd in ["/usr/bin/cargo --version", "~/.cargo/bin/cargo fmt"] {
            assert_eq!(verdict(cmd, &shimmed()), Verdict::Allow, "{cmd}");
        }
    }

    #[test]
    fn the_shim_covers_cargo_and_go() {
        for cmd in ["cargo build", "cargo test -p x", "go test ./..."] {
            assert_eq!(verdict(cmd, &shimmed()), Verdict::Allow, "{cmd}");
        }
        assert!(refused("npx vitest run", &shimmed()));
        assert!(refused("task check", &shimmed()));
    }

    #[test]
    fn advice_names_the_slot_command_and_the_worker_flag() {
        let Verdict::Refuse(m) = verdict("npx vitest run a.test.ts", &bare()) else {
            panic!("allowed")
        };
        assert!(
            m.contains("`slot npx vitest run a.test.ts --maxWorkers=4`"),
            "{m}"
        );
        assert!(m.contains("one slot per worker"), "{m}");
        assert_eq!(m.lines().count(), 1, "{m}");
        let Verdict::Refuse(m) = verdict("npx playwright test --workers=3", &bare()) else {
            panic!("allowed")
        };
        assert!(m.contains("`slot npx playwright test --workers=3`"), "{m}");
        assert!(!m.contains("one slot per worker"), "{m}");
        let Verdict::Refuse(m) = verdict("cd x && cargo test -p y", &bare()) else {
            panic!("allowed")
        };
        assert!(m.contains("`slot cargo test -p y`"), "{m}");
    }

    #[test]
    fn splits_simple_commands() {
        let got = simple_commands("A=1 cargo test 2>&1 | tail -3; echo \"a;b\" && x 'y z'");
        let want: Vec<Vec<String>> = vec![
            vec!["A=1".into(), "cargo".into(), "test".into()],
            vec!["tail".into(), "-3".into()],
            vec!["echo".into(), "a;b".into()],
            vec!["x".into(), "y z".into()],
        ];
        assert_eq!(got, want);
    }

    fn allowed<'a>(cmds: &[&'a str]) -> Vec<&'a str> {
        let pass = |c: &&str| verdict(c, &bare()) == Verdict::Allow;
        cmds.iter().copied().filter(pass).collect()
    }

    fn advised(cmd: &str) -> String {
        let Verdict::Refuse(m) = verdict(cmd, &bare()) else {
            return "allowed".into();
        };
        let from = m.find("Run `").map_or(0, |p| p + 5);
        let to = m.rfind("` instead").unwrap_or(m.len());
        m[from..to].to_string()
    }

    #[test]
    fn refuses_a_build_behind_a_shell_keyword() {
        let cmds = [
            "for p in a b; do task check; done",
            "while true; do task test; done",
            "if ! npx vitest run; then echo x; fi",
            "! task check",
            "{ task check; } 2>&1 | tail -5",
            "until task check; do sleep 5; done",
            "if true; then ls; else task check; fi",
            "if false; then ls; elif task check; then ls; fi",
            "for p in a b\ndo\n  task check\ndone",
        ];
        assert_eq!(allowed(&cmds), Vec::<&str>::new());
    }

    #[test]
    fn refuses_a_build_behind_timeout_options_with_a_value() {
        let cmds = [
            "timeout -k 5 60 task check",
            "timeout -s KILL 60 task check",
            "timeout --kill-after=5 60 task check",
            "timeout --signal KILL 60 task check",
            "timeout --kill-after 5 --foreground 60 task check",
        ];
        assert_eq!(allowed(&cmds), Vec::<&str>::new());
    }

    #[test]
    fn refuses_a_build_behind_env_options_with_a_value() {
        let cmds = [
            "env -u FOO task check",
            "env -C dir task check",
            "env --unset FOO A=1 task check",
            "env -i --chdir dir task check",
        ];
        assert_eq!(allowed(&cmds), Vec::<&str>::new());
    }

    #[test]
    fn refuses_a_build_in_a_shell_flag_cluster_or_eval() {
        let cmds = [
            "bash -euc 'task check'",
            "sh -xc 'task check'",
            "bash -o pipefail -euc 'cd x && task check'",
            "eval 'task check'",
            "eval task check",
        ];
        assert_eq!(allowed(&cmds), Vec::<&str>::new());
    }

    #[test]
    fn advice_is_a_command_that_can_be_pasted() {
        let cases = [
            (
                "pytest -k \"a and b\" tests",
                "slot pytest -k \"a and b\" tests",
            ),
            (
                "pytest -k 'a and b' tests",
                "slot pytest -k 'a and b' tests",
            ),
            (
                "pytest -k a\\ b \"$DIR\"/*.py",
                "slot pytest -k a\\ b \"$DIR\"/*.py",
            ),
            ("bash -c 'pytest -k \"a b\"'", "slot pytest -k \"a b\""),
            ("eval pytest -k '\"a b\"'", "slot pytest -k \"a b\""),
            ("make -j 8", "slot make -j 8"),
            ("make -j 8 2>&1 | tail -3", "slot make -j 8"),
            (
                "npx playwright test --workers 2",
                "slot npx playwright test --workers 2",
            ),
            ("task test -- --retries 3", "slot task test -- --retries 3"),
            ("task check 2>/dev/null", "slot task check"),
            ("cargo test -p y 2>&1", "slot cargo test -p y"),
        ];
        let got: Vec<String> = cases.iter().map(|(cmd, _)| advised(cmd)).collect();
        assert_eq!(got, cases.map(|(_, want)| want));
    }

    #[test]
    fn a_descriptor_digit_is_not_a_word_and_a_trailing_number_is() {
        let cases = [
            ("cargo test 2>&1", "cargo test"),
            ("task check 2>/dev/null", "task check"),
            ("sort 0<in 1>>out", "sort"),
            ("make -j 8", "make -j 8"),
            ("make -j 8 2>&1", "make -j 8"),
            ("echo 2 >out", "echo 2"),
            ("sleep 5", "sleep 5"),
        ];
        let words = |src: &str| simple_commands(src).concat().join(" ");
        let got: Vec<String> = cases.iter().map(|(src, _)| words(src)).collect();
        assert_eq!(got, cases.map(|(_, want)| want));
    }

    #[test]
    fn allows_compound_commands_without_a_build() {
        let cmds = [
            "for f in *.rs; do echo $f; done",
            "if true; then ls; fi",
            "timeout 60 ls",
            "timeout -k 5 60 ls",
            "env -u FOO ls",
            "eval \"$(ssh-agent -s)\"",
            "bash -c 'ls'",
            "! grep -q x file",
            "slot task check",
            "for p in a b; do slot task check; done",
            "timeout -k 5 60 slot task check",
            "for task in check build; do echo $task; done",
            "bash -euc 'ls'",
            "eval",
        ];
        assert_eq!(allowed(&cmds), cmds);
    }
}
