//! The password of the page: one, without a user name.
//!
//! Only its hash is in a file, made by argon2id with [`MEMORY_KIB`], [`PASSES`]
//! and [`LANES`]. That is more than the authors of the crate choose (19 MiB and
//! 2 passes), because it is computed seldom. Whoever reads the file has to spend
//! as much for every guess.
//!
//! The password itself is typed at a terminal or in the page, or given by a
//! script that installs ([`set`]). It is never written anywhere.

use std::fs;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::Path;

use anyhow::{Context, anyhow, bail};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};

use crate::files;

pub(crate) const MEMORY_KIB: u32 = 64 * 1024;
const PASSES: u32 = 3;
const LANES: u32 = 1;

/// In characters.
const SHORTEST: usize = 12;
/// In bytes: with every byte written as `%XX`, as a form does, it still fits in
/// what the page accepts.
const LONGEST: usize = 1024;

/// The hash of the password, as it is in the file.
pub(crate) struct Password(String);

impl Password {
    /// Takes only what [`set`] writes: with other parameters each sign-in could
    /// use more memory than there is, or the hash could be weak.
    pub(crate) fn read(path: &Path) -> anyhow::Result<Self> {
        let text = files::read_secret(path)?.trim().to_owned();
        if !is_ours(&text) {
            bail!(
                "{0} does not hold a password that this version can use: make it again with \
                 deceneo-dashboard set-password",
                path.display()
            );
        }
        Ok(Self(text))
    }

    /// Takes a good part of a second and [`MEMORY_KIB`], whatever was typed.
    pub(crate) fn is(&self, typed: &str) -> bool {
        // The parameters are those written in the hash. The comparison takes the
        // same time wherever the difference is.
        PasswordHash::new(&self.0)
            .is_ok_and(|hash| argon2().verify_password(typed.as_bytes(), &hash).is_ok())
    }
}

fn argon2() -> Argon2<'static> {
    Argon2::new(Algorithm::Argon2id, Version::V0x13, parameters())
}

fn parameters() -> Params {
    #[expect(clippy::expect_used, reason = "constants, and the tests use them")]
    Params::new(MEMORY_KIB, PASSES, LANES, None).expect("the parameters are possible")
}

/// Whether it is a hash that [`hash`] could have made.
fn is_ours(text: &str) -> bool {
    PasswordHash::new(text).is_ok_and(|hash| {
        let ours = parameters();
        let same = Params::try_from(&hash).is_ok_and(|its| {
            (its.m_cost(), its.t_cost(), its.p_cost())
                == (ours.m_cost(), ours.t_cost(), ours.p_cost())
        });
        same && hash.algorithm == Algorithm::Argon2id.ident()
            && hash.version == Some(Version::V0x13.into())
            && hash.salt.is_some()
            && hash
                .hash
                .is_some_and(|hash| hash.len() == Params::DEFAULT_OUTPUT_LEN)
    })
}

/// The hash of a password, as it goes into the file. The password is not judged.
pub fn hash(password: &str) -> anyhow::Result<String> {
    let mut salt = [0; 16];
    getrandom::fill(&mut salt)
        .map_err(|error| anyhow!("the system gives no random numbers: {error}"))?;
    let failed = |error| anyhow!("cannot hash the password: {error}");
    let salt = SaltString::encode_b64(&salt).map_err(failed)?;
    let hash = argon2().hash_password(password.as_bytes(), &salt);
    Ok(hash.map_err(failed)?.to_string())
}

/// Asks for the password, twice and without showing it, and writes its hash to
/// `file`. With `given` it asks nothing and reads the one line of its input.
pub fn set(file: &Path, given: bool) -> anyhow::Result<()> {
    let name = file.display();
    if !given && !io::stdin().is_terminal() {
        bail!("the password has to be typed at a terminal, or given with --stdin");
    }
    // A slip in the name must not cost another secret. A hash of any kind may go,
    // also one that this version does not take.
    match fs::read(file) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("cannot read {name}")),
        Ok(old) if old.trim_ascii().is_empty() || old.starts_with(b"$argon2") => {}
        Ok(_) => bail!(
            "{name} is already there and holds something else: it was left as it is. If it is of \
             no use, remove it first"
        ),
    }
    // Before a password is typed twice for nothing.
    files::check_replaceable(file)?;
    let password = if given {
        read_given()?
    } else {
        ask("New password, at least 12 characters: ")?
    };
    judge(&password)?;
    if !given && ask("Once more: ")? != password {
        bail!("they are not the same: nothing was changed");
    }
    files::replace_secret(file, &format!("{}\n", hash(&password)?))?;
    writeln!(
        io::stderr(),
        "Its hash is in {name}. The dashboard uses it from its next start."
    )?;
    Ok(())
}

/// Reads the password a script gives. More than a line is more likely the wrong
/// file than a password.
fn read_given() -> anyhow::Result<String> {
    let mut text = String::new();
    io::stdin()
        .take(2 * LONGEST as u64)
        .read_to_string(&mut text)
        .map_err(|error| anyhow!("cannot read the password: {}", error.kind()))?;
    let password = text.strip_suffix('\n').unwrap_or(&text);
    if text.is_empty() {
        bail!("no password: nothing was changed");
    }
    if password.contains('\n') {
        bail!("the password is one line, and there are more: nothing was changed");
    }
    Ok(password.to_owned())
}

/// Reads a line from the terminal without showing it.
fn ask(question: &str) -> anyhow::Result<String> {
    let stdin = io::stdin();
    let mut stdin = stdin.lock();
    let mut stderr = io::stderr();
    let shown = tcgetattr(&stdin).context("cannot use this terminal")?;
    let mut hidden = shown.clone();
    hidden.local_modes.remove(LocalModes::ECHO);
    // `Flush`: what was typed before, and could be seen, does not count. If the
    // program is interrupted here the shell puts its terminal right by itself.
    tcsetattr(&stdin, OptionalActions::Flush, &hidden).context("cannot use this terminal")?;
    let mut line = String::new();
    let read = write!(stderr, "{question}").and_then(|()| stdin.read_line(&mut line));
    tcsetattr(&stdin, OptionalActions::Now, &shown).context("cannot use this terminal")?;
    writeln!(stderr)?;
    // The reason of an error can say what was read.
    read.map_err(|error| anyhow!("cannot read the password: {}", error.kind()))?;
    match line.strip_suffix('\n') {
        Some(password) => Ok(password.to_owned()),
        None => bail!("no password: nothing was changed"),
    }
}

/// Whether it can be the password. The reason never repeats any of it.
fn judge(password: &str) -> anyhow::Result<()> {
    if password.chars().any(char::is_control) {
        // An arrow, for example. In the page it would do something else.
        bail!("one of the keys is not a character: nothing was changed");
    }
    if password.chars().count() < SHORTEST {
        bail!("it is shorter than {SHORTEST} characters: nothing was changed");
    }
    if password.len() > LONGEST {
        bail!("it is too long: nothing was changed");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_password_has_12_characters_that_a_browser_can_type() {
        for good in [
            "dodici caratt",
            "èèèèèèèèèèèè",
            " spazi ai lati ",
            &"x".repeat(1024),
        ] {
            assert!(judge(good).is_ok(), "{good}");
        }
        for (bad, reason) in [
            ("", "12 characters"),
            ("undici_____", "12 characters"),
            // 22 bytes, 11 characters.
            ("èèèèèèèèèèè", "12 characters"),
            ("freccia \u{1b}[D indietro", "not a character"),
            (&"x".repeat(1025), "too long"),
        ] {
            let refused = judge(bad).unwrap_err().to_string();
            assert!(refused.contains(reason), "{refused}");
            assert!(bad.is_empty() || !refused.contains(bad), "{refused}");
        }
    }

    #[test]
    fn it_is_argon2id_with_64_mib_and_3_passes() {
        let (one, other) = (
            hash("una password qualsiasi"),
            hash("una password qualsiasi"),
        );
        let (one, other) = (one.unwrap(), other.unwrap());
        assert!(one.starts_with("$argon2id$v=19$m=65536,t=3,p=1$"), "{one}");
        // Each with its own salt.
        assert_ne!(one, other);
        let password = Password(one);
        assert!(password.is("una password qualsiasi"));
        for wrong in [
            "",
            "una password qualsias",
            "una password qualsiasi ",
            "UNA",
        ] {
            assert!(!password.is(wrong), "{wrong}");
        }
    }
}
