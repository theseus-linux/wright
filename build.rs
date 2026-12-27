// Build scripts communicate with cargo through stdout directives.
#![allow(clippy::print_stdout)]

use std::env;
use std::fs;
use std::path::PathBuf;

use clap::CommandFactory;
use clap_complete::Shell;

#[path = "src/cli/mod.rs"]
mod cli;

use cli::Cli;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // build.rs `#[path]`-includes src/cli/mod.rs, which pulls in the whole
    // src/cli/ module tree. Watch the directory (cargo recurses into it) so the
    // script reruns only when the CLI definition actually changes — and never
    // because a listed path is missing, which would force a rebuild every time.
    println!("cargo:rerun-if-changed=src/cli");

    // Tell the main crate that handler functions in src/cli/*.rs may be
    // compiled. The build script itself does NOT see this cfg, so it skips
    // the handler bodies that reference wright_actions.
    println!("cargo::rustc-check-cfg=cfg(with_handlers)");
    println!("cargo::rustc-cfg=with_handlers");

    // 1. Generate shell completions
    let target = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("missing manifest directory"))
                .join("target")
        });
    let completions_out = target.join("completions");
    fs::create_dir_all(&completions_out).expect("failed to create completions output directory");

    let cmd = Cli::command();
    let bin_name = cmd.get_name().to_string();

    for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
        clap_complete::generate_to(shell, &mut cmd.clone(), &bin_name, &completions_out)
            .unwrap_or_else(|e| panic!("failed to generate {:?} completions: {}", shell, e));
    }

    // 2. Generate man pages (clear stale pages from removed subcommands first)
    let man_out = target.join("man");
    fs::create_dir_all(&man_out).expect("failed to create man output directory");
    for entry in fs::read_dir(&man_out).expect("cannot list generated pages") {
        let path = entry.expect("cannot read generated page entry").path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| {
                name == "wright.1" || (name.starts_with("wright-") && name.ends_with(".1"))
            })
        {
            fs::remove_file(path).expect("cannot remove stale wright page");
        }
    }

    let cmd = decorate_command(cmd, "wright".to_string(), "wright".to_string());
    clap_mangen::generate_to(cmd, man_out).expect("failed to generate man pages");
}

fn decorate_command(cmd: clap::Command, page_name: String, command_name: String) -> clap::Command {
    cmd.display_name(page_name.clone())
        .bin_name(command_name.clone())
        .mut_subcommands(|subcommand| {
            let child_page_name = format!("{}-{}", page_name, subcommand.get_name());
            let child_command_name = format!("{} {}", command_name, subcommand.get_name());
            decorate_command(subcommand, child_page_name, child_command_name)
        })
}
