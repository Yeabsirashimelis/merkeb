//! Reading `.env` files, and telling which of their variables belong on a
//! server.

use std::collections::BTreeMap;
use std::path::Path;

/// The text of a file, whatever it was saved as: with or without a byte
/// order mark, in UTF-8 or (as some Windows editors and `echo >` in
/// PowerShell write it) UTF-16.
pub fn decode(bytes: &[u8]) -> String {
    let utf16 = |bytes: &[u8], big_endian: bool| {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                if big_endian {
                    u16::from_be_bytes(*pair)
                } else {
                    u16::from_le_bytes(*pair)
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, false),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, true),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        // No mark, but every other byte is zero: UTF-16 all the same.
        _ if bytes.len() >= 4 && bytes[1] == 0 && bytes[3] == 0 && bytes[0] != 0 => {
            utf16(bytes, false)
        }
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

pub fn read(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|bytes| decode(&bytes))
}

fn is_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The `NAME=value` pairs of a `.env` file, in the order written.
///
/// Understood the way the common loaders do: `#` comments on their own
/// line or after an unquoted value, `export`, single quotes (taken as
/// written), double quotes (with `\n` and the like, and running over
/// several lines).
pub fn parse_pairs(content: &str) -> Vec<(String, String)> {
    let content = content.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut pairs = Vec::new();
    let mut rest = content.as_str();
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n').unwrap_or((rest, ""));
        rest = after;
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = trimmed
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let Some((name, value)) = trimmed.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if !is_name(name) {
            continue;
        }
        let spaced = value.starts_with(char::is_whitespace);
        let value = value.trim_start();
        let parsed = match value.chars().next() {
            Some(quote @ ('"' | '\'' | '`')) => {
                // The value runs to the closing quote, on this line or a
                // later one.
                let body = &value[1..];
                // The rest of the file from there on: the line is a piece
                // of it, so this is the same text, not a copy.
                let from = body.as_ptr() as usize - content.as_ptr() as usize;
                let whole = &content[from..];
                match closing(whole, quote) {
                    Some(end) => {
                        let inside = &whole[..end];
                        // Go on after the line the quote closed on.
                        let consumed = &whole[end..];
                        rest = consumed.split_once('\n').map_or("", |(_, after)| after);
                        if quote == '"' {
                            unescape(inside)
                        } else {
                            inside.to_string()
                        }
                    }
                    // Never closed: take the line as it stands.
                    None => body.trim_end().to_string(),
                }
            }
            _ => {
                let end = value
                    .char_indices()
                    .find(|(at, c)| {
                        // A `#` after a space starts a comment; one inside
                        // or at the start of the value (`#fff`) is the value.
                        *c == '#'
                            && (value[..*at].ends_with(char::is_whitespace) || (*at == 0 && spaced))
                    })
                    .map_or(value.len(), |(at, _)| at);
                value[..end].trim_end().to_string()
            }
        };
        pairs.push((name.to_string(), parsed));
    }
    pairs
}

/// Where the quote that opened a value closes.
fn closing(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' && quote == '"' {
            escaped = true;
        } else if c == quote {
            return Some(at);
        }
    }
    None
}

fn unescape(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            result.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => result.push('\n'),
            Some('r') => result.push('\r'),
            Some('t') => result.push('\t'),
            Some(other @ ('"' | '\\' | '$' | '\'')) => result.push(other),
            Some(other) => {
                result.push('\\');
                result.push(other);
            }
            None => result.push('\\'),
        }
    }
    result
}

/// The variables of a `.env` file by name; a name given twice has its
/// last value.
pub fn parse(content: &str) -> BTreeMap<String, String> {
    parse_pairs(content).into_iter().collect()
}

/// The files an app's variables are read from, a later one winning over an
/// earlier: the general file, this computer's own, and those written for
/// production.
pub const FILES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    ".env.production.local",
];

/// The variables the `.env` files in `dir` hold, and which files were read.
pub fn load(dir: &Path) -> (BTreeMap<String, String>, Vec<&'static str>) {
    let mut variables = BTreeMap::new();
    let mut files = Vec::new();
    for file in FILES {
        if let Some(content) = read(&dir.join(file)) {
            variables.extend(parse(&content));
            files.push(*file);
        }
    }
    (variables, files)
}

/// Why a variable from `.env` is not sent to the server.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum LeftOut {
    /// It says "this is development", which a server is not.
    Development,
    /// Its value is an address on the computer the file was written on.
    ThisComputer,
    /// Its value is a stand-in such as `your-api-key`.
    Placeholder,
}

/// Variables that name the kind of environment, and the values that mean
/// "not production".
const MODES: &[&str] = &[
    "NODE_ENV",
    "APP_ENV",
    "FLASK_ENV",
    "RAILS_ENV",
    "RACK_ENV",
    "DJANGO_ENV",
    "ENVIRONMENT",
    "ENV",
    "GO_ENV",
    "RUST_ENV",
];
const DEBUG_SWITCHES: &[&str] = &["DEBUG", "APP_DEBUG", "FLASK_DEBUG", "DJANGO_DEBUG"];

/// Whether a value is the stand-in an example file ships with, such as
/// `your-api-key`, rather than something that could work.
pub fn is_placeholder(value: &str) -> bool {
    let value = value.trim().to_lowercase();
    const MARKS: &[&str] = &[
        "your-",
        "your_",
        "changeme",
        "change-me",
        "change_me",
        "change-this",
        "change_this",
        "change-in-production",
        "replace-me",
        "replace_me",
        "placeholder",
    ];
    MARKS.iter().any(|mark| value.contains(mark))
        || (value.starts_with('<') && value.ends_with('>'))
        || (value.len() >= 3 && value.chars().all(|c| c == 'x'))
        || value == "todo"
        || value == "secret"
}

/// Whether a value is, or contains, an address on the machine itself.
pub fn points_at_this_computer(value: &str) -> bool {
    let value = value.to_lowercase();
    [
        "localhost",
        "127.0.0.1",
        "0.0.0.0",
        "host.docker.internal",
        "[::1]",
    ]
    .iter()
    .any(|host| {
        value.match_indices(host).any(|(at, _)| {
            // As a host: after `//`, `@` or at the start, not inside a word.
            let before = value[..at].chars().next_back();
            let after = value[at + host.len()..].chars().next();
            !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
                && !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        })
    })
}

/// Whether a variable from a `.env` file should stay off the server, and why.
pub fn left_out(name: &str, value: &str) -> Option<LeftOut> {
    let upper = name.to_uppercase();
    let lower = value.trim().to_lowercase();
    if MODES.contains(&upper.as_str()) && lower != "production" && lower != "prod" {
        return Some(LeftOut::Development);
    }
    if DEBUG_SWITCHES.contains(&upper.as_str())
        && !matches!(lower.as_str(), "" | "0" | "false" | "no" | "off")
    {
        return Some(LeftOut::Development);
    }
    if points_at_this_computer(value) {
        return Some(LeftOut::ThisComputer);
    }
    is_placeholder(value).then_some(LeftOut::Placeholder)
}

/// Services whose keys are issued by somebody else. A made-up value for
/// one of these would never work.
const ISSUERS: &[&str] = &[
    "SUPABASE",
    "CLERK",
    "AUTH0",
    "FIREBASE",
    "STRIPE",
    "GITHUB",
    "GOOGLE",
    "FACEBOOK",
    "TWITTER",
    "APPLE",
    "AWS",
    "AZURE",
    "TWILIO",
    "SENDGRID",
    "MAILGUN",
    "RESEND",
    "OPENAI",
    "ANTHROPIC",
    "PAYPAL",
    "SHOPIFY",
    "SLACK",
    "DISCORD",
    "CLOUDINARY",
    "SENTRY",
    "HASURA",
    "PUSHER",
    "ALGOLIA",
    "OKTA",
    "COGNITO",
    "VAPID",
    "OAUTH",
    "CLIENT",
];

/// Whether a variable is a key the app signs its own sessions or tokens
/// with. Any long random value does for those, unlike a key issued by
/// someone else.
pub fn is_own_signing_secret(name: &str) -> bool {
    let name = name.to_uppercase();
    if ISSUERS.iter().any(|issuer| name.contains(issuer)) {
        return false;
    }
    const EXACT: &[&str] = &["SECRET_KEY", "SECRET_KEY_BASE", "APP_SECRET", "AUTH_SECRET"];
    const OWN: &[&str] = &["JWT", "SESSION", "COOKIE", "NEXTAUTH", "TOKEN_SECRET"];
    EXACT.contains(&name.as_str())
        || (name.contains("SECRET") && OWN.iter().any(|part| name.contains(part)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_comments_and_export_are_understood() {
        let env = parse(
            "# comment\nPLAIN=value\nQUOTED=\"two words\"\nSINGLE='x'\nexport EXPORTED=1\nURL=postgres://u:p@h/db?a=b\n\nBROKEN\n",
        );
        assert_eq!(env["PLAIN"], "value");
        assert_eq!(env["QUOTED"], "two words");
        assert_eq!(env["SINGLE"], "x");
        assert_eq!(env["EXPORTED"], "1");
        assert_eq!(env["URL"], "postgres://u:p@h/db?a=b");
        assert_eq!(env.len(), 5);
    }

    #[test]
    fn a_comment_after_a_value_is_not_part_of_it() {
        let env = parse(
            "PORT=3000 # the dev port\nCOLOR=#fff\nTAG=a#b\nQUOTED=\"keep # this\" # not this\nSINGLE='it''s' # c\nEMPTY=   # nothing\n",
        );
        assert_eq!(env["PORT"], "3000");
        assert_eq!(env["COLOR"], "#fff");
        assert_eq!(env["TAG"], "a#b");
        assert_eq!(env["QUOTED"], "keep # this");
        assert_eq!(env["SINGLE"], "it");
        assert_eq!(env["EMPTY"], "");
    }

    #[test]
    fn keys_over_several_lines_and_escapes_are_read() {
        let env = parse(
            "PRIVATE_KEY=\"-----BEGIN KEY-----\nabc\ndef\n-----END KEY-----\"\nAFTER=1\nESCAPED=\"line one\\nline two \\\"quoted\\\"\"\nLITERAL='no\\nescape'\nUNCLOSED=\"oops\nNEXT=2\n",
        );
        assert_eq!(
            env["PRIVATE_KEY"],
            "-----BEGIN KEY-----\nabc\ndef\n-----END KEY-----"
        );
        assert_eq!(env["AFTER"], "1");
        assert_eq!(env["ESCAPED"], "line one\nline two \"quoted\"");
        assert_eq!(env["LITERAL"], "no\\nescape");
        // A quote that never closes does not swallow the rest of the file.
        assert_eq!(env["UNCLOSED"], "oops");
        assert_eq!(env["NEXT"], "2");
    }

    #[test]
    fn files_from_windows_editors_are_read() {
        let utf8_bom = b"\xEF\xBB\xBFKEY=one\r\nOTHER=two\r\n";
        let env = parse(&decode(utf8_bom));
        assert_eq!(env["KEY"], "one");
        assert_eq!(env["OTHER"], "two");

        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend(
            "KEY=één\r\nOTHER=two\r\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        let env = parse(&decode(&utf16));
        assert_eq!(env["KEY"], "één");
        assert_eq!(env["OTHER"], "two");

        let unmarked: Vec<u8> = "KEY=one\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(parse(&decode(&unmarked))["KEY"], "one");
    }

    #[test]
    fn what_only_makes_sense_on_the_developers_computer_stays_there() {
        use LeftOut::*;
        for (name, value, why) in [
            ("NODE_ENV", "development", Development),
            ("APP_ENV", "local", Development),
            ("DEBUG", "True", Development),
            ("NEXTAUTH_URL", "http://localhost:3000", ThisComputer),
            ("REDIS_URL", "redis://localhost", ThisComputer),
            (
                "DATABASE_URL",
                "mysql://root:pw@127.0.0.1:3306/shop",
                ThisComputer,
            ),
            ("SMTP_HOST", "0.0.0.0", ThisComputer),
            ("STRIPE_KEY", "your-stripe-key", Placeholder),
        ] {
            assert_eq!(left_out(name, value), Some(why), "{name}={value}");
        }
        for (name, value) in [
            ("NODE_ENV", "production"),
            ("DEBUG", "false"),
            ("DEBUG_LEVEL", "info"),
            ("SMTP_HOST", "smtp.gmail.com"),
            ("API_URL", "https://api.example.com"),
            ("ALLOWED", "mylocalhost.example.com"),
            ("GREETING", "hello"),
        ] {
            assert_eq!(left_out(name, value), None, "{name}={value}");
        }
    }

    #[test]
    fn placeholders_are_told_from_real_values() {
        for value in [
            "your-vapid-public-key",
            "your_api_key_here",
            "Your-App-Password",
            "JobTrack <your-email@gmail.com>",
            "<paste key>",
            "changeme",
            "super-secret-change-in-production",
            "xxxx",
        ] {
            assert!(is_placeholder(value), "{value}");
        }
        for value in [
            "smtp.gmail.com",
            "587",
            "false",
            "BPc9F0aX_real-looking-key",
            "me@yourcompany.com",
        ] {
            assert!(!is_placeholder(value), "{value}");
        }
    }

    #[test]
    fn only_the_apps_own_signing_keys_are_generated() {
        for name in [
            "JWT_SECRET",
            "SESSION_SECRET",
            "NEXTAUTH_SECRET",
            "SECRET_KEY",
            "jwt_refresh_secret",
        ] {
            assert!(is_own_signing_secret(name), "{name}");
        }
        for name in [
            "STRIPE_SECRET_KEY",
            "GITHUB_CLIENT_SECRET",
            "SUPABASE_JWT_SECRET",
            "CLERK_SECRET_KEY",
            "SMTP_PASS",
            "VAPID_PRIVATE_KEY",
            "JWT_EXPIRES_IN",
        ] {
            assert!(!is_own_signing_secret(name), "{name}");
        }
    }
}
