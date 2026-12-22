//! What v3 took out of the command line and of the MCP server, and what to use instead.
//! A removed name never runs: it answers with the replacement and exit code `3`.

use clap::CommandFactory;

use crate::cli::Cli;
use crate::redact;

const GUIDE: &str = "https://github.com/IsraelAraujo70/anabasis/blob/main/docs/migrating-to-v3.md";

/// The message for a command line that uses a removed command, with the command to run
/// instead and the arguments it was given. `None` for any other command line.
pub(crate) fn command_message(args: &[String]) -> Option<String> {
    let mut at = subcommand_index(args)?;
    if args[at] == "help" {
        at += 1;
    }
    let (new, why) = match args.get(at)?.as_str() {
        "setup" => ("init", "`init` now does what `setup` did"),
        "suite" => ("run", "`run` takes a spec or a folder of specs"),
        "mutant-suite" => (
            "mutant",
            "`mutant` takes a patch or a folder of patches, in `--mutant`",
        ),
        _ => return None,
    };

    let mut line = vec!["anabasis".to_string()];
    line.extend(args[1..at].iter().map(|arg| shell_quote(arg)));
    line.push(new.to_string());
    line.extend(args[at + 1..].iter().map(|arg| {
        let renamed = match arg.strip_prefix("--mutants") {
            Some(rest) if new == "mutant" && (rest.is_empty() || rest.starts_with('=')) => {
                format!("--mutant{rest}")
            }
            _ => arg.clone(),
        };
        shell_quote(&renamed)
    }));
    Some(format!(
        "'{}' was removed in v3: {why}. Run:\n\n    {}\n\nEverything that changed: {GUIDE}",
        args[at],
        redact::redact_text(&line.join(" "))
    ))
}

/// Position of the subcommand: the first argument that is not a global flag or its value.
fn subcommand_index(args: &[String]) -> Option<usize> {
    let root = Cli::command();
    let takes_value = |flag: &str| {
        root.get_arguments()
            .any(|arg| arg.get_long() == Some(flag) && arg.get_action().takes_values())
    };
    let mut index = 1;
    while let Some(arg) = args.get(index) {
        if !arg.starts_with('-') {
            return Some(index);
        }
        index += if arg.strip_prefix("--").is_some_and(takes_value) {
            2
        } else {
            1
        };
    }
    None
}

fn shell_quote(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c);
    if !arg.is_empty() && arg.chars().all(plain) {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// The message for an MCP tool that v3 removed. `None` for a name that never existed.
pub(crate) fn tool_message(name: &str) -> Option<String> {
    let instead = match name {
        "anabasis_suite" => {
            "call the tool `anabasis_run` with the folder in `spec` (the other arguments are the same)"
        }
        "anabasis_doctor" => "run `anabasis doctor` in a shell",
        "anabasis_setup" => "run `anabasis init` in a shell (`--agents`, `--mcp`, `--level`)",
        "anabasis_mutant" => {
            "run `anabasis mutant <SPEC> --mutant <PATCH>` in a shell (either can be a folder)"
        }
        "anabasis_mutant_suite" => {
            "run `anabasis mutant <SPEC|DIR> --mutant <DIR>` in a shell (`--min-score`, `--min-formal-score`)"
        }
        "anabasis_synthesize" => {
            "run `anabasis synthesize --spec <MODEL.tla> --map <ACTION_MAP>` in a shell"
        }
        "anabasis_pr_proof" => {
            "run `anabasis pr-proof --suite <SUITE_JSON>` in a shell (`--verify <PATH>` to check one)"
        }
        _ => return None,
    };
    Some(format!("the tool '{name}' was removed in v3: {instead}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(line: &str) -> Option<String> {
        let args: Vec<String> = line.split(' ').map(String::from).collect();
        command_message(&args)
    }

    #[test]
    fn shows_the_new_command_with_the_same_arguments() {
        let cases = [
            (
                "anabasis setup --dir api --agents both --mcp --level 2 --force",
                "anabasis init --dir api --agents both --mcp --level 2 --force",
            ),
            (
                "anabasis --config q/anabasis.yaml --slots=4 suite specs --parallel 4 --tag suite",
                "anabasis --config q/anabasis.yaml --slots=4 run specs --parallel 4 --tag suite",
            ),
            (
                "anabasis mutant-suite specs --mutants mutants --min-score 80",
                "anabasis mutant specs --mutant mutants --min-score 80",
            ),
            ("anabasis help setup", "anabasis help init"),
            ("anabasis help suite", "anabasis help run"),
            ("anabasis help mutant-suite", "anabasis help mutant"),
            (
                "anabasis mutant-suite specs --mutants=mutants --repo ../api",
                "anabasis mutant specs --mutant=mutants --repo ../api",
            ),
        ];
        for (old, new) in cases {
            let text = message(old).unwrap();
            assert!(text.contains(&format!("\n    {new}\n")), "{old}:\n{text}");
        }
    }

    #[test]
    fn quotes_what_the_shell_would_change() {
        let args = ["anabasis", "suite", "my specs", "--tag", "it's"].map(String::from);
        let text = command_message(&args).unwrap();
        assert!(
            text.contains(r"anabasis run 'my specs' --tag 'it'\''s'"),
            "{text}"
        );
    }

    #[test]
    fn leaves_other_command_lines_alone() {
        for line in [
            "anabasis",
            "anabasis --help",
            "anabasis help",
            "anabasis help run",
            "anabasis run suite",
            "anabasis --config suite run specs",
            "anabasis pr-proof --suite suite.json",
            "anabasis nope",
        ] {
            assert_eq!(message(line), None, "{line}");
        }
    }
}
