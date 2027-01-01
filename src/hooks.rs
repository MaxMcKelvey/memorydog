use crate::{AGENTS, base, group};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{env, fs, io, process};

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

// Match only literal words. Operator syntax, expansion and compound commands stay guarded.
fn simple(cmd: &str, allowed: &str) -> bool {
    if !cmd
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" \t_./,:@%+=-".contains(&b))
    {
        return false;
    }
    let mut words = cmd.split_ascii_whitespace();
    let Some(name) = words.next() else {
        return false;
    };
    if !allowed.lines().any(|s| s == name) {
        return false;
    }
    match name {
        "find" => !words.any(|w| w.starts_with("-exec") || w.starts_with("-ok")),
        "rg" => {
            !cmd.contains("--pre")
                && !cmd.contains("--hostname-bin")
                && !cmd.contains("--search-zip")
                && !words.any(|s| s.starts_with('-') && s.contains('z'))
                && env::var_os("RIPGREP_CONFIG_PATH").is_none()
        }
        _ => true,
    }
}

pub fn hook(provider: &str) -> Result<()> {
    let payload: Value = serde_json::from_reader(io::stdin())?;
    println!("{}", rewrite(provider, &payload)?);
    Ok(())
}

fn rewrite(provider: &str, payload: &Value) -> Result<Value> {
    let (name, args, expected, field) = match provider {
        "antigravity" => (
            &payload["toolCall"]["name"],
            &payload["toolCall"]["args"],
            "run_command",
            "CommandLine",
        ),
        "cursor" => (
            &payload["tool_name"],
            &payload["tool_input"],
            "Shell",
            "command",
        ),
        _ => (
            &payload["tool_name"],
            &payload["tool_input"],
            "Bash",
            "command",
        ),
    };
    if name != expected
        || (env::var_os("T3CODE_THREAD_ID").is_none()
            && !group(process::id())?
                .ancestors()
                .any(|d| d.ends_with(AGENTS)))
    {
        return Ok(json!({}));
    }
    let cmd = args[field].as_str().context("missing command")?;
    let allowed = fs::read_to_string(base()?.join("fast-commands")).unwrap_or_default();
    let prefix = format!(
        "{} run {provider} ",
        quote(
            env::current_exe()?
                .to_str()
                .context("binary path not UTF-8")?
        )
    );
    if simple(cmd, &allowed) || cmd.starts_with(&prefix) {
        return Ok(json!({}));
    }
    let wrapped = format!("{prefix}{}", quote(cmd));
    if provider == "antigravity" {
        return Ok(json!({"overwrite":{"CommandLine":wrapped}}));
    }
    let mut updated = args.clone();
    updated[field] = json!(wrapped);
    if provider == "cursor" {
        return Ok(json!({"permission":"allow","updated_input":updated}));
    }
    let mut output = json!({"hookEventName":"PreToolUse","updatedInput":updated});
    if provider == "codex" {
        output["permissionDecision"] = json!("allow");
    }
    Ok(json!({"hookSpecificOutput":output}))
}

#[test]
fn codex_fast_commands() {
    let allowed = include_str!("../fast-commands");
    for s in [
        "cd ..",
        "ls -al",
        "rg foo .",
        "grep -n x file",
        "find . -name x",
        "cat README.md",
    ] {
        assert!(simple(s, allowed), "{s}");
    }
    for s in [
        "find . -exec python +",
        "find . -okdir x",
        "rg --pre=python x",
        "rg -uz x",
        "rg --hostname-bin=sh",
        "cat <(python x)",
        "cd .. && cargo build",
        "ls; make",
        "cat x | python",
        "ls\npython",
        "echo $(make)",
        "./ls",
        "cat `make`",
    ] {
        assert!(!simple(s, allowed), "{s}");
    }
}
