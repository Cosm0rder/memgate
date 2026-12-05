mod config;
mod ops;
mod state;
mod sysmem;

use config::Paths;
use ops::{SubmitArgs, cmd_cancel, cmd_config, cmd_internal_run, cmd_status, cmd_submit, cmd_tick};
use std::env;
use std::process::ExitCode;

fn print_root_help() {
    println!(
        "usage: memgate [-h] {{submit,tick,status,cancel,config}} ...\n\
         \n\
         Mac heavy-job memory admission control\n\
         \n\
         positional arguments:\n\
           {{submit,tick,status,cancel,config}}\n\
             submit              Submit a job for admission control\n\
             tick                Reap finished jobs, drain queue FIFO, and check alerts\n\
             status              Show memory usage, running jobs, and queued jobs\n\
             cancel              Cancel a queued or running job\n\
             config              Show effective configuration values\n\
         \n\
         options:\n\
           -h, --help            show this help message and exit"
    );
}

fn print_submit_help() {
    println!(
        "usage: memgate submit [-h] --name NAME --est-gib EST_GIB [--cwd CWD] [--force] ...\n\
         \n\
         positional arguments:\n\
           command            Command to execute (pass after `--`)\n\
         \n\
         options:\n\
           -h, --help         show this help message and exit\n\
           --name NAME        Human-readable job name\n\
           --est-gib EST_GIB  Estimated memory footprint in GiB\n\
           --cwd CWD          Working directory for the command\n\
           --force            Bypass admission gate (still recorded in state and ledger)"
    );
}

fn print_status_help() {
    println!(
        "usage: memgate status [-h] [--json]\n\
         \n\
         options:\n\
           -h, --help  show this help message and exit\n\
           --json      Output status as JSON"
    );
}

fn print_cancel_help() {
    println!(
        "usage: memgate cancel [-h] job_id\n\
         \n\
         positional arguments:\n\
           job_id      Job ID to cancel\n\
         \n\
         options:\n\
           -h, --help  show this help message and exit"
    );
}

fn print_simple_help(sub: &str) {
    println!(
        "usage: memgate {sub} [-h]\n\
         \n\
         options:\n\
           -h, --help  show this help message and exit"
    );
}

fn arg_error(usage: &str, msg: &str) -> i32 {
    eprintln!("usage: {usage}");
    eprintln!("memgate: error: {msg}");
    2
}

fn parse_and_run(args: &[String]) -> Result<i32, String> {
    if args.is_empty() {
        return Ok(arg_error(
            "memgate [-h] {submit,tick,status,cancel,config} ...",
            "the following arguments are required: subcommand",
        ));
    }

    if args[0] == "-h" || args[0] == "--help" {
        print_root_help();
        return Ok(0);
    }

    let sub = args[0].as_str();
    let rest = &args[1..];
    let paths = Paths::resolve()?;

    match sub {
        "submit" => {
            let mut name: Option<String> = None;
            let mut est_gib: Option<f64> = None;
            let mut cwd: Option<String> = None;
            let mut force = false;
            let mut command: Vec<String> = Vec::new();

            let usage = "memgate submit [-h] --name NAME --est-gib EST_GIB [--cwd CWD] [--force] ...";
            let mut i = 0;
            while i < rest.len() {
                let tok = rest[i].as_str();
                if tok == "--" {
                    command.extend(rest[i..].iter().cloned());
                    break;
                }
                if tok == "-h" || tok == "--help" {
                    print_submit_help();
                    return Ok(0);
                }
                if tok == "--force" {
                    force = true;
                    i += 1;
                    continue;
                }
                if tok == "--name" {
                    i += 1;
                    if i >= rest.len() {
                        return Ok(arg_error(usage, "argument --name: expected one argument"));
                    }
                    name = Some(rest[i].clone());
                    i += 1;
                    continue;
                }
                if let Some(val) = tok.strip_prefix("--name=") {
                    name = Some(val.to_string());
                    i += 1;
                    continue;
                }
                if tok == "--est-gib" {
                    i += 1;
                    if i >= rest.len() {
                        return Ok(arg_error(usage, "argument --est-gib: expected one argument"));
                    }
                    match rest[i].trim().parse::<f64>() {
                        Ok(v) => est_gib = Some(v),
                        Err(_) => {
                            return Ok(arg_error(
                                usage,
                                &format!("argument --est-gib: invalid float value: {:?}", rest[i]),
                            ));
                        }
                    }
                    i += 1;
                    continue;
                }
                if let Some(val) = tok.strip_prefix("--est-gib=") {
                    match val.trim().parse::<f64>() {
                        Ok(v) => est_gib = Some(v),
                        Err(_) => {
                            return Ok(arg_error(
                                usage,
                                &format!("argument --est-gib: invalid float value: {val:?}"),
                            ));
                        }
                    }
                    i += 1;
                    continue;
                }
                if tok == "--cwd" {
                    i += 1;
                    if i >= rest.len() {
                        return Ok(arg_error(usage, "argument --cwd: expected one argument"));
                    }
                    cwd = Some(rest[i].clone());
                    i += 1;
                    continue;
                }
                if let Some(val) = tok.strip_prefix("--cwd=") {
                    cwd = Some(val.to_string());
                    i += 1;
                    continue;
                }
                if tok.starts_with('-') {
                    return Ok(arg_error(usage, &format!("unrecognized arguments: {tok}")));
                }
                command.extend(rest[i..].iter().cloned());
                break;
            }

            let mut missing = Vec::new();
            if name.is_none() {
                missing.push("--name");
            }
            if est_gib.is_none() {
                missing.push("--est-gib");
            }
            if !missing.is_empty() {
                return Ok(arg_error(
                    usage,
                    &format!("the following arguments are required: {}", missing.join(", ")),
                ));
            }

            paths.ensure_dirs()?;
            cmd_submit(
                &paths,
                SubmitArgs {
                    name: name.unwrap(),
                    est_gib: est_gib.unwrap(),
                    cwd,
                    force,
                    command,
                },
            )
        }
        "tick" => {
            for tok in rest {
                if tok == "-h" || tok == "--help" {
                    print_simple_help("tick");
                    return Ok(0);
                }
                return Ok(arg_error(
                    "memgate tick [-h]",
                    &format!("unrecognized arguments: {tok}"),
                ));
            }
            paths.ensure_dirs()?;
            cmd_tick(&paths)
        }
        "status" => {
            let mut json_flag = false;
            for tok in rest {
                if tok == "-h" || tok == "--help" {
                    print_status_help();
                    return Ok(0);
                } else if tok == "--json" {
                    json_flag = true;
                } else {
                    return Ok(arg_error(
                        "memgate status [-h] [--json]",
                        &format!("unrecognized arguments: {tok}"),
                    ));
                }
            }
            paths.ensure_dirs()?;
            cmd_status(&paths, json_flag)
        }
        "cancel" => {
            let mut job_id: Option<String> = None;
            let usage = "memgate cancel [-h] job_id";
            let mut after_dashdash = false;
            for tok in rest {
                if !after_dashdash && tok == "--" {
                    after_dashdash = true;
                    continue;
                }
                if !after_dashdash && (tok == "-h" || tok == "--help") {
                    print_cancel_help();
                    return Ok(0);
                }
                if !after_dashdash && tok.starts_with('-') {
                    return Ok(arg_error(usage, &format!("unrecognized arguments: {tok}")));
                }
                if job_id.is_none() {
                    job_id = Some(tok.clone());
                } else {
                    return Ok(arg_error(usage, &format!("unrecognized arguments: {tok}")));
                }
            }
            let Some(jid) = job_id else {
                return Ok(arg_error(usage, "the following arguments are required: job_id"));
            };
            paths.ensure_dirs()?;
            cmd_cancel(&paths, &jid)
        }
        "config" => {
            for tok in rest {
                if tok == "-h" || tok == "--help" {
                    print_simple_help("config");
                    return Ok(0);
                }
                return Ok(arg_error(
                    "memgate config [-h]",
                    &format!("unrecognized arguments: {tok}"),
                ));
            }
            paths.ensure_dirs()?;
            cmd_config(&paths)
        }
        "_run" => {
            let mut job_id: Option<String> = None;
            let usage = "memgate _run [-h] job_id";
            for tok in rest {
                if tok == "-h" || tok == "--help" {
                    print_simple_help("_run");
                    return Ok(0);
                }
                if job_id.is_none() {
                    job_id = Some(tok.clone());
                } else {
                    return Ok(arg_error(usage, &format!("unrecognized arguments: {tok}")));
                }
            }
            let Some(jid) = job_id else {
                return Ok(arg_error(usage, "the following arguments are required: job_id"));
            };
            paths.ensure_dirs()?;
            cmd_internal_run(&paths, &jid)
        }
        other => Ok(arg_error(
            "memgate [-h] {submit,tick,status,cancel,config} ...",
            &format!(
                "argument subcommand: invalid choice: {other:?} (choose from 'submit', 'tick', 'status', 'cancel', 'config')"
            ),
        )),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match parse_and_run(&args) {
        Ok(code) => ExitCode::from((code & 0xFF) as u8),
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::from(1)
        }
    }
}
