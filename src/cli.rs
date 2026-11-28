//! The command line surface.
//!
//! The whole surface is declared here even where the command is not built yet,
//! so `--help` describes the tool rather than the half of it that happens to
//! exist. Unimplemented commands fail immediately and say so.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::pointer::{Button, Wheel};
use crate::ByteSize;

#[derive(Debug, Parser)]
#[command(
    name = "vitro",
    // Cargo.toml holds 0.0.0; the release workflow and the flake both stamp
    // the version into it before building.
    version,
    about = "Disposable development VMs driven from a CLI",
    // `vitro` with no arguments reports status rather than printing usage.
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Build a golden image from installation media
    Build {
        /// An `[images.*]` key from the configuration
        image: String,
        /// Keep the working directory or lume VM when the build fails
        #[arg(long)]
        keep_failed: bool,
    },

    /// Start a VM from a golden image
    ///
    /// With a command after `--`, run it in the new VM and exit with its exit
    /// code. With `--rm`, destroy the VM afterwards, whatever happened; with
    /// `--rm` and no command, open a shell and destroy the VM when it closes.
    // A script takes the words after `--` as its arguments, so the two belong
    // to one group that the command-only options can require.
    #[command(group(clap::ArgGroup::new("payload").multiple(true)))]
    Run {
        /// An `[images.*]` key from the configuration
        image: String,
        /// Destroy the VM once the command or shell is done
        #[arg(long)]
        rm: bool,
        /// Copy this host directory into the guest and run the command in it
        #[arg(long, value_name = "DIR", requires = "payload")]
        sync: Option<PathBuf>,
        /// Run the command in this guest directory
        #[arg(long, value_name = "DIR", requires = "payload")]
        cwd: Option<String>,
        /// Set a variable for the command; may be repeated
        #[arg(long = "env", value_name = "NAME=VALUE", requires = "payload")]
        env: Vec<String>,
        /// Run this host script in the new VM instead of a command; the words
        /// after `--` are its arguments
        #[arg(long, value_name = "FILE", group = "payload")]
        script: Option<PathBuf>,
        /// The command to run, after `--`
        #[arg(last = true, value_name = "COMMAND", group = "payload")]
        command: Vec<String>,
        /// Name the VM instead of generating one
        #[arg(long)]
        name: Option<String>,
        /// CPUs for this VM instead of the image's
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        cpus: Option<u32>,
        /// Memory for this VM instead of the image's, such as `16G`
        #[arg(long, value_name = "SIZE")]
        memory: Option<ByteSize>,
        /// Start from this golden image instead of the configured one: a name
        /// in the golden directory, a path, or for lume the VM to clone
        #[arg(long, value_name = "NAME|PATH")]
        golden: Option<String>,
    },

    /// Run the project's command on its images, each in a fresh VM
    ///
    /// The project is described by the nearest `vitro.toml` at or above the
    /// current directory. Each image gets a new VM, the project copied in, the
    /// command, and the VM destroyed afterwards.
    Test {
        /// Images to run on instead of the project's `images`
        images: Vec<String>,
        /// Appended to the project's command, after `--`
        #[arg(last = true, value_name = "ARGS")]
        extra: Vec<String>,
    },

    /// Run a command in a VM and pass its exit code through
    ///
    /// The VM can be left out while only one is running: when the first word
    /// names no VM, the whole line is the command. A `--` between the VM and
    /// the command is taken as a separator, as `run` takes it.
    Exec {
        /// Copy this host directory into the guest first, minus what
        /// .gitignore leaves out, and run the command inside it
        #[arg(long, value_name = "DIR")]
        sync: Option<PathBuf>,
        /// Run the command in this guest directory
        #[arg(long, value_name = "DIR")]
        cwd: Option<String>,
        /// Set a variable for the command; may be repeated
        #[arg(long = "env", value_name = "NAME=VALUE")]
        env: Vec<String>,
        /// Copy this host script into the guest, run it with the words after
        /// the VM as its arguments, and remove it. A Windows guest takes
        /// .ps1, .cmd or .bat
        #[arg(long, value_name = "FILE")]
        script: Option<PathBuf>,
        /// Leave the command running in the guest and print its job, for
        /// `vitro attach` to follow
        #[arg(long, conflicts_with = "script")]
        detach: bool,
        #[arg(
            trailing_var_arg = true,
            required_unless_present = "script",
            value_name = "VM] [COMMAND"
        )]
        args: Vec<String>,
    },

    /// Open an interactive shell in a VM
    Ssh { name: Option<String> },

    /// Follow a job's output until it ends, and exit with its exit code
    ///
    /// The job is written `<vm>:<id>`, as `exec --detach` printed it, or
    /// `:<id>` while only one VM is running. Ctrl-C stops following; the job
    /// goes on.
    Attach { job: String },

    /// List the jobs in a VM and how each stands
    Jobs { name: Option<String> },

    /// Restart a VM's guest and return once it is back
    ///
    /// Unlike `wait` after a restart asked for some other way, this cannot
    /// return early: it waits for a different boot, not just for an answer.
    Restart {
        name: Option<String>,
        /// Also wait for somebody to be logged in to the desktop (Windows, macOS)
        #[arg(long)]
        desktop: bool,
        /// Give up after this long, such as `90s` or `10m`; the image's boot
        /// timeout by default
        #[arg(long, value_name = "DURATION", value_parser = humantime::parse_duration)]
        timeout: Option<std::time::Duration>,
    },

    /// Wait until a VM answers over SSH again, or has a desktop
    ///
    /// For after the guest restarts, or before launching a GUI program on a
    /// desktop that auto-logon has not reached yet.
    Wait {
        name: Option<String>,
        /// Also wait for somebody to be logged in to the desktop (Windows, macOS)
        #[arg(long)]
        desktop: bool,
        /// Give up after this long, such as `90s` or `10m`; the image's boot
        /// timeout by default
        #[arg(long, value_name = "DURATION", value_parser = humantime::parse_duration)]
        timeout: Option<std::time::Duration>,
    },

    /// Copy files and directories between the host and a VM
    ///
    /// A guest path is written `<vm>:<path>`, or `:<path>` while only one VM
    /// is running; a relative one starts in the guest account's home.
    Cp {
        #[arg(required = true, num_args = 2.., value_name = "SOURCE]... [DEST")]
        operands: Vec<String>,
    },

    /// Stop a VM and delete its overlay
    Destroy {
        name: Option<String>,
        /// Destroy every VM
        #[arg(long, conflicts_with = "name")]
        all: bool,
        /// Wait for the guest to shut down cleanly
        #[arg(long)]
        graceful: bool,
    },

    /// Turn a running VM into a new golden image
    Promote {
        name: String,
        /// Write the new golden image here instead of the generated name
        #[arg(long = "as")]
        as_name: Option<String>,
        /// Keep the stopped VM instead of destroying it
        #[arg(long)]
        keep: bool,
        /// Overwrite an existing golden image
        #[arg(long)]
        force: bool,
    },

    /// List VMs and golden images
    Ls {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
        /// Remove records whose process is gone
        #[arg(long)]
        prune: bool,
    },

    /// Print an ssh_config block for one or every VM
    SshConfig {
        name: Option<String>,
        /// Update the include file vitro owns
        #[arg(long)]
        write: bool,
    },

    /// Forward guest ports to the host until interrupted
    Forward {
        name: String,
        /// `<hostport>[:<guestport>]`
        #[arg(required = true)]
        ports: Vec<String>,
    },

    /// Print a VM's SSH port and nothing else
    Port { name: Option<String> },

    /// Print a VM's record as JSON
    Inspect { name: Option<String> },

    /// Get from nothing to a guest you can build, step by step
    Setup,

    /// Create the SSH key vitro authorises guests with
    Keygen {
        /// Replace an existing key, locking out every image built with the old one
        #[arg(long)]
        force: bool,
    },

    /// Check everything `run` and `build` depend on
    Doctor,

    /// Print a completion script for a shell
    ///
    /// For example `vitro completions fish > ~/.config/fish/completions/vitro.fish`,
    /// or `source <(vitro completions bash)` in `.bashrc`.
    Completions { shell: clap_complete::Shell },

    /// Show what is running and what to do next
    Status {
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },

    /// Save a picture of the guest's screen
    Screenshot {
        name: Option<String>,
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
    },

    /// Press keys on the guest's keyboard, chord by chord
    ///
    /// Each chord is QEMU key names joined by `-`: `shift-a`, `ctrl-alt-delete`,
    /// `ret`. A key on its own is pressed and released, so `shift_r` taps it.
    Key {
        name: String,
        #[arg(required = true, value_name = "CHORD")]
        chords: Vec<String>,
        /// Milliseconds between chords
        #[arg(long, default_value_t = 80)]
        delay: u64,
    },

    /// Click a mouse button on the guest's screen
    ///
    /// `x` and `y` are pixels of the screen as `vitro screenshot` saves it.
    Click {
        name: String,
        x: u32,
        y: u32,
        #[arg(long, value_enum, default_value_t = Button::Left)]
        button: Button,
        /// Clicks in a row: 2 is a double click
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
        /// Keys to hold down meanwhile, named as `vitro key` names them:
        /// `shift`, `ctrl-alt`
        #[arg(long, value_name = "CHORD")]
        with: Option<String>,
    },

    /// Turn the mouse wheel with the pointer over a pixel of the guest's screen
    Scroll {
        name: String,
        x: u32,
        y: u32,
        #[arg(value_enum)]
        direction: Wheel,
        /// Notches to turn
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
        /// Keys to hold down meanwhile, named as `vitro key` names them:
        /// `shift`, `ctrl-alt`
        #[arg(long, value_name = "CHORD")]
        with: Option<String>,
    },

    /// Move the mouse pointer over a pixel of the guest's screen and leave it
    Hover { name: String, x: u32, y: u32 },

    /// Drag with a mouse button held, from one pixel of the guest's screen to
    /// another
    Drag {
        name: String,
        from_x: u32,
        from_y: u32,
        to_x: u32,
        to_y: u32,
        #[arg(long, value_enum, default_value_t = Button::Left)]
        button: Button,
        /// Keys to hold down meanwhile, named as `vitro key` names them:
        /// `shift`, `ctrl-alt`
        #[arg(long, value_name = "CHORD")]
        with: Option<String>,
    },

    /// Start a program on the guest's desktop
    Launch {
        #[arg(trailing_var_arg = true, required = true, value_name = "VM] [COMMAND")]
        args: Vec<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_command_line_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn no_arguments_means_status() {
        let cli = Cli::try_parse_from(["vitro"]).unwrap();
        assert!(cli.command.is_none());
    }

    #[test]
    fn exec_keeps_the_guest_command_intact() {
        let cli =
            Cli::try_parse_from(["vitro", "exec", "vm1", "cargo", "test", "--", "-q"]).unwrap();

        let Some(Command::Exec { args, .. }) = cli.command else {
            panic!("expected exec");
        };
        assert_eq!(args, ["vm1", "cargo", "test", "--", "-q"]);
    }

    #[test]
    fn exec_options_go_before_the_vm_and_everything_after_belongs_to_the_guest() {
        let cli = Cli::try_parse_from([
            "vitro", "exec", "--cwd", "src", "--env", "A=1", "--env", "B=2", "vm1", "ls", "--cwd",
        ])
        .unwrap();

        let Some(Command::Exec { cwd, env, args, .. }) = cli.command else {
            panic!("expected exec");
        };
        assert_eq!(cwd.as_deref(), Some("src"));
        assert_eq!(env, ["A=1", "B=2"]);
        assert_eq!(args, ["vm1", "ls", "--cwd"]);
    }

    #[test]
    fn run_takes_its_command_after_the_separator() {
        let cli = Cli::try_parse_from([
            "vitro", "run", "--rm", "windows", "--", "cargo", "test", "--", "-q",
        ])
        .unwrap();

        let Some(Command::Run {
            image, rm, command, ..
        }) = cli.command
        else {
            panic!("expected run");
        };
        assert_eq!(image, "windows");
        assert!(rm);
        assert_eq!(command, ["cargo", "test", "--", "-q"]);
    }

    #[test]
    fn run_takes_a_script_and_hands_it_the_words_after_the_separator() {
        let cli = Cli::try_parse_from([
            "vitro",
            "run",
            "--rm",
            "--sync",
            ".",
            "--script",
            "setup.ps1",
            "windows",
            "--",
            "-Fast",
        ])
        .unwrap();

        let Some(Command::Run {
            script, command, ..
        }) = cli.command
        else {
            panic!("expected run");
        };
        assert_eq!(script.as_deref(), Some(std::path::Path::new("setup.ps1")));
        assert_eq!(command, ["-Fast"]);
    }

    #[test]
    fn run_options_for_a_command_need_a_command() {
        for flag in [["--sync", "."], ["--cwd", "src"], ["--env", "A=1"]] {
            let mut args = vec!["vitro", "run", "linux"];
            args.extend(flag);
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn destroy_takes_a_name_or_all_but_not_both() {
        assert!(Cli::try_parse_from(["vitro", "destroy", "vm1"]).is_ok());
        assert!(Cli::try_parse_from(["vitro", "destroy", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["vitro", "destroy", "vm1", "--all"]).is_err());
    }

    #[test]
    fn key_takes_its_chords_in_order() {
        let cli =
            Cli::try_parse_from(["vitro", "key", "vm1", "shift_r", "shift-k", "ret"]).unwrap();

        let Some(Command::Key {
            name,
            chords,
            delay,
        }) = cli.command
        else {
            panic!("expected key");
        };
        assert_eq!(name, "vm1");
        assert_eq!(chords, ["shift_r", "shift-k", "ret"]);
        assert_eq!(delay, 80);
    }

    #[test]
    fn a_click_is_one_press_of_the_left_button_unless_told_otherwise() {
        let cli = Cli::try_parse_from(["vitro", "click", "vm1", "10", "20"]).unwrap();

        let Some(Command::Click { button, count, .. }) = cli.command else {
            panic!("expected click");
        };
        assert_eq!(button, Button::Left);
        assert_eq!(count, 1);
    }

    #[test]
    fn a_click_takes_another_button_and_a_count() {
        let cli = Cli::try_parse_from([
            "vitro", "click", "vm1", "10", "20", "--button", "right", "--count", "2",
        ])
        .unwrap();

        let Some(Command::Click { button, count, .. }) = cli.command else {
            panic!("expected click");
        };
        assert_eq!(button, Button::Right);
        assert_eq!(count, 2);
    }

    #[test]
    fn a_click_or_a_scroll_of_nothing_is_refused() {
        assert!(Cli::try_parse_from(["vitro", "click", "vm1", "1", "2", "--count", "0"]).is_err());
        assert!(
            Cli::try_parse_from(["vitro", "scroll", "vm1", "1", "2", "up", "--count", "0"])
                .is_err()
        );
    }

    #[test]
    fn a_scroll_names_its_direction() {
        let cli = Cli::try_parse_from(["vitro", "scroll", "vm1", "10", "20", "down"]).unwrap();

        let Some(Command::Scroll {
            direction, count, ..
        }) = cli.command
        else {
            panic!("expected scroll");
        };
        assert_eq!(direction, Wheel::Down);
        assert_eq!(count, 1);
        assert!(Cli::try_parse_from(["vitro", "scroll", "vm1", "10", "20", "left"]).is_err());
    }

    #[test]
    fn a_click_a_scroll_and_a_drag_can_hold_keys_down() {
        let cli = Cli::try_parse_from([
            "vitro", "scroll", "vm1", "10", "20", "down", "--with", "shift",
        ])
        .unwrap();
        let Some(Command::Scroll { with, .. }) = cli.command else {
            panic!("expected scroll");
        };
        assert_eq!(with.as_deref(), Some("shift"));

        let cli = Cli::try_parse_from(["vitro", "click", "vm1", "1", "2", "--with", "ctrl-shift"])
            .unwrap();
        let Some(Command::Click { with, .. }) = cli.command else {
            panic!("expected click");
        };
        assert_eq!(with.as_deref(), Some("ctrl-shift"));

        let cli =
            Cli::try_parse_from(["vitro", "drag", "vm1", "1", "2", "3", "4", "--with", "alt"])
                .unwrap();
        let Some(Command::Drag { with, .. }) = cli.command else {
            panic!("expected drag");
        };
        assert_eq!(with.as_deref(), Some("alt"));
    }

    #[test]
    fn a_drag_takes_where_it_starts_and_where_it_ends() {
        let cli = Cli::try_parse_from(["vitro", "drag", "vm1", "1", "2", "3", "4"]).unwrap();

        let Some(Command::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            button,
            ..
        }) = cli.command
        else {
            panic!("expected drag");
        };
        assert_eq!((from_x, from_y, to_x, to_y), (1, 2, 3, 4));
        assert_eq!(button, Button::Left);
    }

    #[test]
    fn an_unknown_subcommand_is_a_usage_error() {
        let err = Cli::try_parse_from(["vitro", "summon"]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }
}
