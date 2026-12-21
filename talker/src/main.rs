use clap::{CommandFactory, Parser};

use talker::core::console::{self, Stream};
use talker::{cli, gui};

#[derive(Parser)]
#[command(
    name = "talker",
    version,
    // Suppress clap's auto `-V` so we can override with lowercase
    // `-v` below. The `version,` line above is still needed so
    // `#[command(version)]` knows what version string to print.
    disable_version_flag = true,
    about = "Send NMEA0183, ASCII, UTF, and binary data over serial and network connections",
    long_about = "Send NMEA0183, ASCII, UTF, and binary data over serial and network \
                  connections. Talker drives one or more send-only channels (serial, \
                  UDP unicast, broadcast or multicast) on a profile-defined \
                  schedule. Run with --gui for the graphical editor, or with \
                  --profile / --profile-path on the command line to start sending \
                  immediately. Profiles are TOML files (see \
                  profiles/profile.example.toml in the release archive) and live in the \
                  OS-appropriate config directory by default."
)]
struct TopArgs {
    /// Print version information and exit.
    #[arg(
        short = 'v',
        long,
        action = clap::ArgAction::Version,
        help = "Print version information and exit."
    )]
    version: Option<bool>,

    /// Launch the graphical interface instead of the headless CLI runner.
    #[arg(
        short = 'g',
        long,
        conflicts_with_all = ["echo", "echo_format", "no_tag"],
        help = "Launch the graphical interface instead of the headless CLI runner.",
        long_help = "Launch the graphical interface instead of the headless CLI \
                     runner. Without a profile the GUI opens an empty editor. \
                     `--profile` / \
                     `--profile-path` are honoured, with `--profile-dir`, and the \
                     named profile is loaded on startup. Remove --gui to use \
                     --echo, --echo-format or --no-tag. The --log-file and \
                     --quiet options only affect the headless mode."
    )]
    gui: bool,

    #[command(flatten)]
    cli: cli::Args,
}

fn main() {
    // Leading blank line before any output (clap's help / error /
    // version, our own help-on-no-args, or the GUI / CLI's own
    // logs). Visually separates talker from a busy shell prompt.
    // Clap strips leading whitespace from `about` strings, so this
    // can't be done declaratively in the attribute. Nothing printed here
    // may panic on a stream nobody reads (ADR-093).
    // Never touch redirected stdout here. A full pipe would prevent
    // startup and bypass the echo writer's deadline.
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        console::print(Stream::Out, "");
    }
    let args = TopArgs::parse();

    // No actionable arg → behave like `-h` rather than dropping
    // into `cli::run` and bailing with "no profile specified". The
    // user sees the full option list right away.
    let nothing_to_do = !args.gui
        && args.cli.profile.is_none()
        && args.cli.profile_path.is_none()
        && !args.cli.list_profiles;
    if nothing_to_do {
        let _ = TopArgs::command().print_help();
        console::print(Stream::Out, "");
        return;
    }

    if args.gui {
        let initial_profile = match args.cli.profile_file() {
            Ok(path) => path,
            Err(e) => {
                console::print(Stream::Err, format_args!("\nerror: {e:#}"));
                std::process::exit(1);
            }
        };
        if let Err(e) = gui::run(initial_profile, args.cli.profile_dir) {
            console::print(Stream::Err, format_args!("\nerror: {e:#}"));
            std::process::exit(1);
        }
        return;
    }

    // The exit code says how the run ended (ADR-060); an internal error is 1.
    match cli::run(args.cli) {
        Ok(0) => {}
        Ok(code) => std::process::exit(i32::from(code)),
        Err(e) => {
            console::print(Stream::Err, format_args!("\nerror: {e:#}"));
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn gui_rejects_explicit_echo_options_before_startup() {
        for (args, flag) in [
            (&["--gui", "--echo"][..], "--echo"),
            (&["-e", "-g"], "--echo"),
            (&["--gui", "--echo-format", "hex"], "--echo-format"),
            (&["--echo-format=rendered", "--gui"], "--echo-format"),
            (&["--gui", "--no-tag"], "--no-tag"),
        ] {
            let err = TopArgs::try_parse_from(
                ["talker", "--profile-path", "absent.toml"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .err()
            .unwrap_or_else(|| panic!("accepted {args:?}"));
            assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
            let message = err.to_string();
            assert!(
                message.contains("--gui") && message.contains(flag),
                "{message}"
            );
        }
    }

    #[test]
    fn implicit_format_allows_gui_and_echo_stays_available_headless() {
        for args in [&["--gui"][..], &["-g", "--profile", "gps"]] {
            let parsed =
                TopArgs::try_parse_from(["talker"].into_iter().chain(args.iter().copied()))
                    .unwrap();
            assert!(parsed.gui && !parsed.cli.echo);
        }
        for format in ["rendered", "raw", "hex"] {
            let parsed = TopArgs::try_parse_from([
                "talker",
                "--profile",
                "gps",
                "--quiet",
                "-e",
                "--no-tag",
                "--echo-format",
                format,
            ])
            .unwrap();
            assert!(!parsed.gui && parsed.cli.echo && parsed.cli.quiet && parsed.cli.no_tag);
        }
    }

    #[test]
    fn both_help_views_identify_the_three_cli_only_echo_options() {
        let command = TopArgs::command();
        for option in ["echo", "echo-format", "no-tag"] {
            let arg = command
                .get_arguments()
                .find(|a| a.get_long() == Some(option))
                .unwrap();
            for help in [arg.get_help(), arg.get_long_help()] {
                assert!(help.unwrap().to_string().contains("CLI only"), "--{option}");
            }
        }
    }
}
