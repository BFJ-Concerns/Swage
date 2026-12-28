//! `swage-login`, the command a program asks Swage for a stored login with.
//!
//! It is this same binary under another name, so that nothing more is
//! installed. It prints what was asked for and a line ending, which is what
//! programs that take a "password command" read, and says on standard error
//! why it has nothing to print.

use std::ffi::OsString;
use std::path::Path;

use swage_protocol::hosting::{LoginFetchRequest, LoginFetchResponse, LoginPart};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::server::{EXCHANGE_TIMEOUT, LONGEST_LINE};
use super::{CALL_ENV, PROGRAM, SOCKET_ENV};

const USAGE: &str = "\
Usage: swage-login [--username] NAME

Prints the password, token, key or current one-time code. A leading login:
marks a listed reference, so login:login:mail selects the login called
login:mail. Other names can also be given bare. It works for a program an
agent runs, while that run goes on.

  --username  print the user name or address kept with the login instead
  --help      print this";

/// Whether the binary was started as [`PROGRAM`].
pub fn is_invocation(args: &[OsString]) -> bool {
    args.first()
        .and_then(|program| Path::new(program).file_name())
        .is_some_and(|name| name == PROGRAM)
}

/// Run [`PROGRAM`] with `args`, its own name left out, and return its exit
/// code.
pub async fn run_program(args: &[OsString]) -> i32 {
    let mut request = match read_arguments(args) {
        Ok(Some(request)) => request,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(problem) => {
            eprintln!("{PROGRAM}: {problem}\n\n{USAGE}");
            return 2;
        }
    };
    let Some(socket) = std::env::var_os(SOCKET_ENV) else {
        eprintln!(
            "{PROGRAM}: no login was given: only a program that an agent runs in Swage can fetch one"
        );
        return 1;
    };
    request.call = std::env::var(CALL_ENV)
        .ok()
        .and_then(|call| call.parse().ok());
    match fetch(Path::new(&socket), &request).await {
        Ok(LoginFetchResponse::Given(value)) => {
            println!("{value}");
            0
        }
        Ok(LoginFetchResponse::Refused(why)) => {
            eprintln!("{PROGRAM}: {why}");
            1
        }
        Err(error) => {
            eprintln!(
                "{PROGRAM}: no login was given: Swage did not answer, or the run this program \
                 belongs to has ended ({error})"
            );
            1
        }
    }
}

/// What the arguments ask for; `None` where they ask for the usage.
fn read_arguments(args: &[OsString]) -> Result<Option<LoginFetchRequest>, String> {
    let mut part = LoginPart::Value;
    let mut name = None;
    let mut options = true;
    for arg in args {
        let arg = arg
            .to_str()
            .ok_or_else(|| "a login's name is text".to_owned())?;
        match arg {
            "--" if options => options = false,
            "--help" | "-h" if options => return Ok(None),
            "--username" if options => part = LoginPart::Username,
            unknown if options && unknown.starts_with('-') => {
                return Err(format!("there is no option {unknown}"));
            }
            _ if name.is_some() => {
                return Err("name one login; put quotes around a name with spaces in it".into());
            }
            given => name = Some(given.to_owned()),
        }
    }
    let name = name
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| "name the login to print".to_owned())?;
    Ok(Some(LoginFetchRequest {
        name,
        part,
        call: None,
    }))
}

async fn fetch(socket: &Path, request: &LoginFetchRequest) -> std::io::Result<LoginFetchResponse> {
    tokio::time::timeout(EXCHANGE_TIMEOUT, async {
        let mut stream = UnixStream::connect(socket).await?;
        let mut body = serde_json::to_vec(request).map_err(std::io::Error::other)?;
        body.push(b'\n');
        stream.write_all(&body).await?;
        let mut line = String::new();
        // A value escaped for the wire can be longer than the value.
        BufReader::new(stream)
            .take(LONGEST_LINE * 6)
            .read_line(&mut line)
            .await?;
        serde_json::from_str(&line).map_err(std::io::Error::other)
    })
    .await
    .map_err(std::io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(args: &[&str]) -> Result<Option<LoginFetchRequest>, String> {
        read_arguments(&args.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn the_command_is_known_by_its_name() {
        for (program, is_it) in [
            ("swage-login", true),
            ("/run/user/1000/swage/login-1.bin/swage-login", true),
            ("/usr/bin/swage", false),
        ] {
            assert_eq!(is_invocation(&[program.into(), "mail".into()]), is_it);
        }
        assert!(!is_invocation(&[]));
    }

    #[test]
    fn one_login_and_one_part_of_it_are_asked_for() {
        let asked = |name: &str, part| {
            Ok(Some(LoginFetchRequest {
                name: name.into(),
                part,
                call: None,
            }))
        };
        assert_eq!(read(&["mail"]), asked("mail", LoginPart::Value));
        assert_eq!(
            read(&["--username", "my mail"]),
            asked("my mail", LoginPart::Username)
        );
        assert_eq!(read(&["--", "-odd"]), asked("-odd", LoginPart::Value));
        assert_eq!(read(&["--help"]), Ok(None));
        for wrong in [&[][..], &["my", "mail"], &["--seed", "mail"], &[" "]] {
            assert!(read(wrong).is_err(), "{wrong:?}");
        }
    }
}
