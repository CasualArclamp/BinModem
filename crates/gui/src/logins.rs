//! The PPP logins: several accounts to log in to a far end with, each with a
//! name, so that a call can use one without the user name and password being
//! typed again.
//!
//! A file of its own beside `contacts.txt` and the settings, one login to a
//! line, so that it can be edited by hand, copied to another machine or
//! deleted without touching anything else:
//!
//! ```text
//! Netstalgia | rory | ppp | hunter 2
//! ```
//!
//! The login's name, the user name, what to type at the far end's prompt once
//! logged in (empty starts PPP at the prompt), and the password. The password
//! is last, and is everything after the third bar exactly as written, so that
//! it can hold a bar or a space of its own.
//!
//! The password is in plain text, as `account_password` in the settings file
//! is: anyone who can read the file can read it. Use passwords made up for
//! these accounts.

use std::path::PathBuf;

use login::Account;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Login {
    /// What the window and the contacts call it.
    pub name: String,
    pub account: Account,
    /// What to type at the far end's prompt once logged in.
    pub command: String,
}

/// Where the file lives: the same per-user directory as the settings.
fn path() -> Option<PathBuf> {
    crate::remembered::directory().map(|dir| dir.join("logins.txt"))
}

const HEADER: &str = "# BinModem PPP logins: name | user | then type | password (plain text, everything after the third bar)\n";

/// Read the logins. A missing or unreadable file is no logins yet.
pub fn load() -> Vec<Login> {
    path().and_then(|p| std::fs::read_to_string(p).ok()).map(|text| parse(&text)).unwrap_or_default()
}

/// Write them back, whole.
pub fn save(logins: &[Login]) -> std::io::Result<()> {
    let Some(p) = path() else { return Ok(()) };
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(p, render(logins))
}

pub fn parse(text: &str) -> Vec<Login> {
    text.lines()
        .map(|l| l.trim_start().trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.splitn(4, '|');
            let name = fields.next()?.trim().to_owned();
            let user = fields.next()?.trim().to_owned();
            let command = fields.next()?.trim().to_owned();
            // The one space `render` puts after the bar is not the password's.
            let password = fields.next().unwrap_or("");
            let password = password.strip_prefix(' ').unwrap_or(password).to_owned();
            if name.is_empty() {
                return None;
            }
            Some(Login { name, account: Account { name: user, password }, command })
        })
        .collect()
}

pub fn render(logins: &[Login]) -> String {
    let mut text = HEADER.to_owned();
    for l in logins {
        // A bar would split these fields; it is the one character they
        // cannot keep. The password can, because it is last.
        let clean = |s: &str| s.replace('|', "/").trim().to_owned();
        text.push_str(&format!(
            "{} | {} | {} | {}\n",
            clean(&l.name),
            clean(&l.account.name),
            clean(&l.command),
            l.account.password.replace(['\r', '\n'], "")
        ));
    }
    text
}

/// The login with this name, if any. Case and the spaces round it do not
/// count, so that a name typed into `contacts.txt` by hand still finds it.
pub fn find(logins: &[Login], name: &str) -> Option<usize> {
    let name = name.trim();
    (!name.is_empty()).then(|| logins.iter().position(|l| l.name.trim().eq_ignore_ascii_case(name))).flatten()
}

/// A name no other login has: `wanted` itself, or `wanted 2`, `wanted 3`...
/// `except` is the login being renamed, which may keep its own name.
pub fn unique_name(logins: &[Login], wanted: &str, except: Option<usize>) -> String {
    let wanted = wanted.trim().replace('|', "/");
    let wanted = if wanted.is_empty() { "login".to_owned() } else { wanted };
    let taken = |name: &str| find(logins, name).is_some_and(|i| Some(i) != except);
    if !taken(&wanted) {
        return wanted;
    }
    (2..).map(|n| format!("{wanted} {n}")).find(|n| !taken(n)).unwrap_or(wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(name: &str, user: &str, password: &str, command: &str) -> Login {
        Login { name: name.into(), account: Account::new(user, password), command: command.into() }
    }

    #[test]
    fn a_file_reads_back_as_it_was_written() {
        let logins = vec![
            login("Netstalgia", "rory", "hunter 2", "ppp"),
            login("Slacker BBS", "guest", "", ""),
            login("Odd", "a", " bar | and spaces ", "start ppp"),
        ];
        assert_eq!(parse(&render(&logins)), logins);
    }

    #[test]
    fn a_line_typed_by_hand_reads() {
        let logins = parse("# header\n\n  Home RAS|test|ppp|pass\r\nno password | u | ppp\n| nameless | ppp | x\n");
        assert_eq!(logins, vec![login("Home RAS", "test", "pass", "ppp"), login("no password", "u", "", "ppp")]);
    }

    #[test]
    fn a_bar_in_a_name_does_not_split_the_line() {
        let logins = vec![login("A|B", "u|v", "p", "c|d")];
        assert_eq!(parse(&render(&logins)), vec![login("A/B", "u/v", "p", "c/d")]);
    }

    #[test]
    fn names_are_found_without_case_and_kept_apart() {
        let logins = vec![login("Netstalgia", "", "", ""), login("Netstalgia 2", "", "", "")];
        assert_eq!(find(&logins, " netstalgia "), Some(0));
        assert_eq!(find(&logins, ""), None);
        assert_eq!(find(&logins, "Other"), None);
        assert_eq!(unique_name(&logins, "Netstalgia", None), "Netstalgia 3");
        assert_eq!(unique_name(&logins, "Netstalgia", Some(0)), "Netstalgia");
        assert_eq!(unique_name(&logins, "  ", None), "login");
        assert_eq!(unique_name(&logins, "New", None), "New");
    }
}
