//! The command line. The server is configured through environment variables
//! (`pornvault settings` lists them); the arguments only pick what to do.

use std::io::{self, BufRead, IsTerminal, Write};

use clap::{Parser, Subcommand};

use crate::settings::{self, Settings};

/// Serves a media library you manage yourself. Configured with environment
/// variables: `pornvault settings` lists them.
#[derive(Debug, Parser)]
#[command(version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the server (what happens with no command).
    Serve,
    /// Create the first admin account, then exit. For when the one-time
    /// /setup link can't be opened from the server's own machine, as in a
    /// container. Run it with the server stopped: the server locks
    /// STATE_DIR.
    CreateAdmin {
        username: String,
        /// Read the password from one line of standard input instead of
        /// asking for it twice on the terminal.
        #[arg(long)]
        password_stdin: bool,
    },
    /// List the environment variables the server reads, with their defaults.
    Settings,
}

/// `pornvault settings`: the README's settings tables, as plain text.
pub fn print_settings(out: &mut impl Write) -> io::Result<()> {
    writeln!(
        out,
        "PornVault reads these environment variables. Unset means the default.\n\
         Switches take on/off, 1/0, true/false or yes/no; durations take a unit\n\
         (500ms, 90s, 15m, 48h, 30d, 1h 30m). A value that is set but unusable\n\
         stops the server at startup with an error naming the variable.\n"
    )?;
    for row in settings::documented() {
        writeln!(
            out,
            "{} (default: {})",
            row.names.join(", "),
            plain(row.default)
        )?;
        let mut line = String::new();
        for word in plain(row.meaning).split_whitespace() {
            if !line.is_empty() && 4 + line.len() + 1 + word.len() > 80 {
                writeln!(out, "    {line}")?;
                line.clear();
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        writeln!(out, "    {line}\n")?;
    }
    Ok(())
}

/// Markdown to plain text, for what the settings tables use: code spans and
/// `[text](target)` links.
fn plain(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(i) = rest.find(['`', '[']) {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        if let Some(code) = rest.strip_prefix('`') {
            rest = code;
        } else if let Some((text, after)) = rest[1..].split_once("](")
            && let Some((_, after)) = after.split_once(')')
        {
            out.push_str(text);
            rest = after;
        } else {
            out.push('[');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// `pornvault create-admin`.
pub fn create_admin(username: &str, password_stdin: bool) -> io::Result<()> {
    let settings = Settings::from_vars(&settings::Vars::env())?;
    // The same checks as the server: a STATE_DIR that overlaps the cache or
    // the library is refused, and a running server holds the lock.
    let state = crate::open_state_dir(
        &settings.state_dir,
        &[&settings.cache_dir, &settings.media_root],
    )?;
    let stdin = io::stdin();
    let (password, confirm) = if password_stdin {
        let line = read_line(&mut stdin.lock())?;
        (line.clone(), line)
    } else if stdin.is_terminal() {
        let echo = EchoOff::new()?;
        let password = prompt("Password: ")?;
        let confirm = prompt("Again: ")?;
        drop(echo);
        (password, confirm)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "standard input isn't a terminal: pass --password-stdin to read the password from it",
        ));
    };
    let admin = vaultauth::create_first_admin(&state, username, &password, &confirm)
        .map_err(|why| io::Error::new(io::ErrorKind::InvalidInput, why))?;
    println!(
        "Created admin {:?}. Start the server and log in.",
        admin.username
    );
    Ok(())
}

fn prompt(label: &str) -> io::Result<String> {
    let mut err = io::stderr();
    write!(err, "{label}")?;
    err.flush()?;
    let line = read_line(&mut io::stdin().lock());
    // The newline the user typed wasn't echoed.
    writeln!(err)?;
    line
}

/// One line, without its line ending.
fn read_line(input: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "no password given",
        ));
    }
    let len = line.trim_end_matches(['\r', '\n']).len();
    line.truncate(len);
    Ok(line)
}

/// Turns the terminal's echo off until dropped, so a typed password isn't
/// shown.
struct EchoOff(rustix::termios::Termios);

impl EchoOff {
    fn new() -> io::Result<EchoOff> {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        let saved = tcgetattr(io::stdin())?;
        let mut quiet = saved.clone();
        quiet.local_modes.remove(LocalModes::ECHO);
        tcsetattr(io::stdin(), OptionalActions::Now, &quiet)?;
        Ok(EchoOff(saved))
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        let _ =
            rustix::termios::tcsetattr(io::stdin(), rustix::termios::OptionalActions::Now, &self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_drops_code_spans_and_link_targets() {
        assert_eq!(plain("`./media`"), "./media");
        assert_eq!(
            plain("Only folders with a `section.toml` (see [Sections](#sections))"),
            "Only folders with a section.toml (see Sections)"
        );
        assert_eq!(plain("a [b c"), "a [b c");
    }

    #[test]
    fn the_settings_listing_names_every_documented_variable() {
        let mut out = Vec::new();
        print_settings(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        for row in settings::documented() {
            for name in row.names {
                assert!(text.contains(name), "{name} missing");
            }
        }
        assert!(text.contains("FFMPEG, FFPROBE (default: ffmpeg / ffprobe)"));
        assert!(text.lines().all(|l| l.chars().count() <= 80));
    }

    #[test]
    fn password_lines_lose_only_their_line_ending() {
        let mut input = io::Cursor::new(" two words \r\nnext\n");
        assert_eq!(read_line(&mut input).unwrap(), " two words ");
        assert_eq!(read_line(&mut input).unwrap(), "next");
        assert!(read_line(&mut input).is_err());
    }

    #[test]
    fn the_command_line_parses() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let cli =
            Cli::try_parse_from(["pornvault", "create-admin", "aya", "--password-stdin"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::CreateAdmin { ref username, password_stdin: true }) if username == "aya"
        ));
        assert!(
            Cli::try_parse_from(["pornvault"])
                .unwrap()
                .command
                .is_none()
        );
    }
}
