mod chains;
mod commands;
mod config;
mod exec;
mod marker;
mod patch;
mod patch_export;
mod revset;
mod series;
mod session;
mod util;
mod vendor;

use std::env;

use futures::executor::block_on;

use crate::commands::apply::cmd_apply;
use crate::commands::clean::cmd_clean;
use crate::commands::eval::eval_entry;
use crate::commands::pop::cmd_pop;
use crate::commands::replace::{cmd_vendor_rebase, eval_replace};
use crate::commands::status::cmd_status;
use crate::series::parse_directive;
use crate::session::App;

const BASIC_HELP: &str = "usage:\n  jjpatch [--series <path>] <command> [options]\n  jjpatch [--series <path>] apply [--base <rev>]\n  jjpatch [--series <path>] pop\n  jjpatch [--series <path>] status\n  jjpatch clean [--workspace <name>] [--all]\n  jjpatch [--series <path>] eval [--replace <rev>] ['<directive>']\n  jjpatch vendor <dir> <repo[@<rev>]>\n  jjpatch vendor-rebase <dir> [<rev>]\n  jjpatch exec <shell command...>\n\n--series defaults to <repo>/patches/series; only pop creates it.";

pub(crate) type Result<T> = std::result::Result<T, String>;

fn main() {
    if let Err(err) = block_on(run()) {
        eprintln!("jjpatch: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut global_series: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--series" => {
                i += 1;
                global_series = Some(
                    args.get(i)
                        .ok_or_else(|| "--series requires a path".to_string())?
                        .clone(),
                );
            }
            "-h" | "--help" => {
                println!("{BASIC_HELP}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("jjpatch {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown global argument: {other}\n{BASIC_HELP}"));
            }
            _ => break,
        }
        i += 1;
    }
    if i >= args.len() {
        println!("{BASIC_HELP}");
        return Ok(());
    }
    let command = args[i].as_str();
    let rest = &args[i + 1..];

    if command == "eval" {
        let mut series_opt = global_series.clone();
        let mut replace: Option<String> = None;
        let mut directive_parts: Vec<String> = Vec::new();
        let mut j = 0;
        while j < rest.len() {
            if !directive_parts.is_empty() {
                directive_parts.push(rest[j].clone());
                j += 1;
                continue;
            }
            match rest[j].as_str() {
                "--series" => {
                    j += 1;
                    series_opt = Some(
                        rest.get(j)
                            .ok_or_else(|| "--series requires a path".to_string())?
                            .clone(),
                    );
                }
                "--replace" => {
                    j += 1;
                    replace = Some(
                        rest.get(j)
                            .ok_or_else(|| "--replace requires a revision".to_string())?
                            .clone(),
                    );
                }
                "-h" | "--help" => {
                    println!("{BASIC_HELP}");
                    return Ok(());
                }
                "--" => {
                    j += 1;
                    while j < rest.len() {
                        directive_parts.push(rest[j].clone());
                        j += 1;
                    }
                    break;
                }
                other => directive_parts.push(other.to_string()),
            }
            j += 1;
        }
        let directive = if directive_parts.is_empty() {
            None
        } else {
            let joined = directive_parts.join(" ");
            if joined.trim().is_empty() {
                None
            } else {
                Some(joined)
            }
        };
        let mut app = App::open().await?;
        return match (replace, directive) {
            (None, None) => {
                eval_replace(&mut app, "@-", None, series_opt.as_deref()).await
            }
            (None, Some(directive)) => {
                let entry = parse_directive(&directive)?;
                eval_entry(&mut app, &entry, series_opt.as_deref()).await
            }
            (Some(rev), directive) => {
                eval_replace(&mut app, &rev, directive.as_deref(), series_opt.as_deref()).await
            }
        };
    }

    if command == "vendor-rebase" {
        if rest.iter().any(|a| a == "-h" || a == "--help") {
            println!("{BASIC_HELP}");
            return Ok(());
        }
        if rest.is_empty() || rest.len() > 2 {
            return Err(format!(
                "usage: jjpatch vendor-rebase <dir> [<rev>]\n{BASIC_HELP}"
            ));
        }
        let mut app = App::open().await?;
        return cmd_vendor_rebase(&mut app, &rest[0], rest.get(1).map(|s| s.as_str())).await;
    }

    if command == "vendor" || command == "exec" {
        if rest.iter().any(|a| a == "-h" || a == "--help") {
            println!("{BASIC_HELP}");
            return Ok(());
        }
        let directive = match command {
            "vendor" => {
                if rest.len() != 2 {
                    return Err(format!(
                        "usage: jjpatch vendor <dir> <repo[@<rev>]>\n{BASIC_HELP}"
                    ));
                }
                format!("[VENDOR] {} {}", rest[0], rest[1])
            }
            "exec" => {
                if rest.is_empty() {
                    return Err(format!(
                        "usage: jjpatch exec <shell command...>\n{BASIC_HELP}"
                    ));
                }
                format!("[EXEC] {}", rest.join(" "))
            }
            _ => unreachable!(),
        };
        let entry = parse_directive(&directive)?;
        let mut app = App::open().await?;
        return eval_entry(&mut app, &entry, None).await;
    }

    let mut series_opt = global_series;
    let mut base_opt: Option<String> = None;
    let mut workspace_opt: Option<String> = None;
    let mut all_workspaces = false;
    let mut j = 0;
    while j < rest.len() {
        match rest[j].as_str() {
            "--series" => {
                j += 1;
                series_opt = Some(
                    rest.get(j)
                        .ok_or_else(|| "--series requires a path".to_string())?
                        .clone(),
                );
            }
            "--base" if command == "apply" => {
                j += 1;
                base_opt = Some(
                    rest.get(j)
                        .ok_or_else(|| "--base requires a revision".to_string())?
                        .clone(),
                );
            }
            "--workspace" if command == "clean" => {
                j += 1;
                workspace_opt = Some(
                    rest.get(j)
                        .ok_or_else(|| "--workspace requires a name".to_string())?
                        .clone(),
                );
            }
            "--all" if command == "clean" => {
                all_workspaces = true;
            }
            "-h" | "--help" => {
                println!("{BASIC_HELP}");
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}\n{BASIC_HELP}")),
        }
        j += 1;
    }

    let mut app = App::open().await?;
    match command {
        "apply" => cmd_apply(&mut app, series_opt.as_deref(), base_opt.as_deref()).await,
        "pop" => cmd_pop(&mut app, series_opt.as_deref()).await,
        "status" => cmd_status(&mut app, series_opt.as_deref()).await,
        "clean" => cmd_clean(&mut app, workspace_opt.as_deref(), all_workspaces).await,
        other => Err(format!("unknown command: {other}\n{BASIC_HELP}")),
    }
}

