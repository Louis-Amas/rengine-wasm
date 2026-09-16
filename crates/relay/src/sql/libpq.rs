//! libpq connection-string normalisation for `tokio-postgres`.
//!
//! `tokio_postgres::Config` parses a subset of libpq's keywords: `sslmode`
//! only accepts `disable | prefer | require`, and any keyword it does not know
//! is a hard error. A standard libpq TLS URL such as
//! `postgres://…/relay?sslmode=verify-full&sslrootcert=/etc/ssl/relay-ca.pem`
//! would therefore fail to parse and disable Relay tracking at startup.
//! [`normalize`] rewrites the string before it is parsed:
//!
//! * `sslmode=verify-ca | verify-full` → `require`. `native-tls` always
//!   verifies the certificate chain **and** the host name, so `require` is
//!   already `verify-full` here (`verify-ca` becomes slightly stricter than
//!   libpq's, which skips the host-name check). `allow` → `prefer`, and the
//!   deprecated `requiressl=1` → `sslmode=require`.
//! * `sslrootcert=<path>` is removed and returned in [`Normalized::root_cert`]
//!   so the caller can add the PEM certificate(s) to the TLS connector;
//!   `sslrootcert=system` is simply removed (the platform store is already
//!   the default).
//! * Every other libpq-only keyword ([`LIBPQ_ONLY_KEYS`]) is removed and
//!   listed in [`Normalized::dropped`] so the caller can warn. Keywords that
//!   are unknown to *both* libraries are left in place so a typo still fails
//!   loudly instead of silently changing the connection.
//!
//! Both syntaxes are supported (URL and `key=value` pairs). Untouched
//! parameters are copied byte for byte and a string that needs no change is
//! returned verbatim, so credentials never pass through this module as
//! decoded values. When the `key=value` syntax cannot be tokenized (an
//! unterminated quote, say), the string is returned unchanged and
//! `tokio-postgres` reports the error.

use std::{borrow::Cow, iter, path::PathBuf, str};

/// libpq keywords `tokio-postgres` does not implement. They are removed (and
/// reported) rather than passed through, because the parser would otherwise
/// reject the whole string.
pub(crate) const LIBPQ_ONLY_KEYS: &[&str] = &[
    "client_encoding",
    "fallback_application_name",
    "gssdelegation",
    "gssencmode",
    "gsslib",
    "keepalives_count",
    "krbsrvname",
    "passfile",
    "replication",
    "require_auth",
    "requirepeer",
    "service",
    "servicefile",
    "ssl_max_protocol_version",
    "ssl_min_protocol_version",
    "sslcert",
    "sslcertmode",
    "sslcompression",
    "sslcrl",
    "sslcrldir",
    "sslkey",
    "sslpassword",
    "sslsni",
];

const URL_PREFIXES: [&str; 2] = ["postgres://", "postgresql://"];

/// Outcome of [`normalize`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Normalized {
    /// Connection string in the subset `tokio_postgres::Config::parse`
    /// accepts (identical to the input when nothing had to change).
    pub(crate) connection_string: String,
    /// `sslrootcert` PEM path (percent-decoded / unquoted), unless it was
    /// `system`.
    pub(crate) root_cert: Option<PathBuf>,
    /// libpq-only keywords removed from the string, in order. Keys only,
    /// never values: `sslpassword` is one of them.
    pub(crate) dropped: Vec<String>,
    /// `(original parameter, replacement)` when the TLS mode was rewritten.
    pub(crate) ssl_mode_rewrite: Option<(String, &'static str)>,
}

/// One `key=value` parameter with the text it was written as.
struct Param<'a> {
    key: Cow<'a, str>,
    value: Cow<'a, str>,
    /// The parameter exactly as written; copied through when kept.
    raw: &'a str,
}

/// What to do with one parameter.
enum Rule {
    /// Copy the parameter verbatim.
    Keep,
    /// Replace the whole parameter with this text.
    Replace(&'static str),
    /// Remove the parameter, reporting its key when `report`.
    Drop { report: bool },
    /// Remove the parameter; its value is the root certificate path.
    RootCert,
}

fn rule(key: &str, value: &str) -> Rule {
    match key {
        "sslmode" => match value {
            "verify-ca" | "verify-full" => Rule::Replace("sslmode=require"),
            "allow" => Rule::Replace("sslmode=prefer"),
            _ => Rule::Keep,
        },
        "requiressl" => {
            if value == "1" {
                Rule::Replace("sslmode=require")
            } else {
                Rule::Drop { report: true }
            }
        }
        "sslrootcert" => {
            if value == "system" {
                Rule::Drop { report: false }
            } else {
                Rule::RootCert
            }
        }
        key if LIBPQ_ONLY_KEYS.contains(&key) => Rule::Drop { report: true },
        _ => Rule::Keep,
    }
}

/// Rewrite `raw` into the dialect `tokio-postgres` accepts (see the module
/// docs). Never fails: what cannot be tokenized is returned unchanged.
pub(crate) fn normalize(raw: &str) -> Normalized {
    let mut normalized = Normalized {
        connection_string: raw.to_owned(),
        ..Normalized::default()
    };
    match split_url(raw) {
        Some((head, Some(query))) => {
            let params = query.split('&').map(url_param).collect();
            let (kept, changed) = normalized.apply(params);
            if changed {
                normalized.connection_string = if kept.is_empty() {
                    head.to_owned()
                } else {
                    format!("{head}?{}", kept.join("&"))
                };
            }
        }
        Some((_, None)) => {}
        None => {
            if let Some(params) = key_value_params(raw) {
                let (kept, changed) = normalized.apply(params);
                if changed {
                    normalized.connection_string = kept.join(" ");
                }
            }
        }
    }
    normalized
}

impl Normalized {
    /// Apply the rules to every parameter; returns the text of the kept
    /// parameters and whether anything changed.
    fn apply<'a>(&mut self, params: Vec<Param<'a>>) -> (Vec<&'a str>, bool) {
        let mut kept = Vec::with_capacity(params.len());
        let mut changed = false;
        for param in params {
            match rule(&param.key, &param.value) {
                Rule::Keep => kept.push(param.raw),
                Rule::Replace(text) => {
                    self.ssl_mode_rewrite = Some((format!("{}={}", param.key, param.value), text));
                    kept.push(text);
                    changed = true;
                }
                Rule::Drop { report } => {
                    if report {
                        self.dropped.push(param.key.into_owned());
                    }
                    changed = true;
                }
                Rule::RootCert => {
                    self.root_cert = Some(PathBuf::from(param.value.into_owned()));
                    changed = true;
                }
            }
        }
        (kept, changed)
    }
}

/// `(text before the `?`, query string)` for the URL syntax, `None` for the
/// `key=value` syntax. Mirrors `tokio-postgres`: the credentials end at the
/// first `@`, so a raw `?` inside the password does not start the query.
fn split_url(raw: &str) -> Option<(&str, Option<&str>)> {
    let prefix = URL_PREFIXES
        .iter()
        .find(|prefix| raw.starts_with(*prefix))?;
    let rest = &raw[prefix.len()..];
    let after_credentials = rest.find('@').map_or(0, |at| at + 1);
    match rest[after_credentials..].find('?') {
        Some(offset) => {
            let head_len = prefix.len() + after_credentials + offset;
            Some((&raw[..head_len], Some(&raw[head_len + 1..])))
        }
        None => Some((raw, None)),
    }
}

/// One `key=value` query segment. A segment without `=` gets an empty key,
/// matches no rule and is copied through for `tokio-postgres` to reject.
fn url_param(segment: &str) -> Param<'_> {
    let (key, value) = segment.split_once('=').unwrap_or(("", ""));
    Param {
        key: percent_decode(key),
        value: percent_decode(value),
        raw: segment,
    }
}

/// `%XX` decoding as `tokio-postgres` does it: invalid sequences pass
/// through, `+` is not a space, non-UTF-8 output keeps the encoded text.
fn percent_decode(text: &str) -> Cow<'_, str> {
    if !text.contains('%') {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                out.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map_or(Cow::Borrowed(text), Cow::Owned)
}

fn hex_value(byte: u8) -> Option<u8> {
    char::from(byte)
        .to_digit(16)
        .and_then(|digit| u8::try_from(digit).ok())
}

/// Tokenize the `key = value` syntax the way `tokio-postgres` does (simple
/// values with `\` escapes, single-quoted values). `None` when the input is
/// something it would reject or silently truncate; the caller then leaves
/// the string alone.
fn key_value_params(raw: &str) -> Option<Vec<Param<'_>>> {
    let mut scanner = Scanner::new(raw);
    let mut params = Vec::new();
    loop {
        scanner.skip_ws();
        let start = scanner.pos();
        if start == raw.len() {
            return Some(params);
        }
        while scanner
            .peek()
            .is_some_and(|c| !c.is_whitespace() && c != '=')
        {
            scanner.bump();
        }
        let key = &raw[start..scanner.pos()];
        if key.is_empty() {
            return None;
        }
        scanner.skip_ws();
        if scanner.bump() != Some('=') {
            return None;
        }
        scanner.skip_ws();
        let value = scanner.value()?;
        params.push(Param {
            key: Cow::Borrowed(key),
            value: Cow::Owned(value),
            raw: &raw[start..scanner.pos()],
        });
    }
}

struct Scanner<'a> {
    raw: &'a str,
    chars: iter::Peekable<str::CharIndices<'a>>,
}

impl<'a> Scanner<'a> {
    fn new(raw: &'a str) -> Self {
        Self {
            raw,
            chars: raw.char_indices().peekable(),
        }
    }

    /// Byte offset of the next unread character (or the end of input).
    fn pos(&mut self) -> usize {
        self.chars.peek().map_or(self.raw.len(), |&(i, _)| i)
    }

    fn peek(&mut self) -> Option<char> {
        self.chars.peek().map(|&(_, c)| c)
    }

    fn bump(&mut self) -> Option<char> {
        self.chars.next().map(|(_, c)| c)
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.bump();
        }
    }

    /// A quoted or simple value; `None` when unterminated or empty (both are
    /// errors in `tokio-postgres`).
    fn value(&mut self) -> Option<String> {
        let mut value = String::new();
        if self.peek() == Some('\'') {
            self.bump();
            loop {
                match self.bump()? {
                    '\'' => return Some(value),
                    '\\' => value.push(self.bump()?),
                    c => value.push(c),
                }
            }
        }
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                break;
            }
            self.bump();
            if c == '\\' {
                if let Some(escaped) = self.bump() {
                    value.push(escaped);
                }
            } else {
                value.push(c);
            }
        }
        (!value.is_empty()).then_some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio_postgres::{config::SslMode, Config};

    fn parses(text: &str) -> Config {
        text.parse()
            .unwrap_or_else(|error| panic!("{text:?} must parse: {error}"))
    }

    #[test]
    fn url_verify_full_with_root_cert_maps_to_require_and_extracts_the_path() {
        let normalized = normalize(
            "postgres://ro:s3cret@db.internal:6432/relay?sslmode=verify-full&sslrootcert=/etc/ssl/relay-ca.pem&application_name=x",
        );
        assert_eq!(
            normalized.connection_string,
            "postgres://ro:s3cret@db.internal:6432/relay?sslmode=require&application_name=x"
        );
        assert_eq!(
            normalized.root_cert.as_deref(),
            Some(Path::new("/etc/ssl/relay-ca.pem"))
        );
        assert!(normalized.dropped.is_empty());
        assert_eq!(
            normalized.ssl_mode_rewrite,
            Some(("sslmode=verify-full".to_owned(), "sslmode=require"))
        );

        let config = parses(&normalized.connection_string);
        assert_eq!(config.get_ssl_mode(), SslMode::Require);
        assert_eq!(config.get_password(), Some(&b"s3cret"[..]));
        assert_eq!(config.get_dbname(), Some("relay"));
        assert_eq!(config.get_application_name(), Some("x"));
        assert_eq!(config.get_ports(), &[6432]);
    }

    #[test]
    fn url_verify_ca_allow_and_percent_encoded_paths() {
        let verify_ca = normalize(
            "postgres://ro@db/relay?sslmode=verify-ca&sslrootcert=%2Fetc%2Fssl%2Frelay%20ca.pem",
        );
        assert_eq!(
            verify_ca.connection_string,
            "postgres://ro@db/relay?sslmode=require"
        );
        assert_eq!(
            verify_ca.root_cert.as_deref(),
            Some(Path::new("/etc/ssl/relay ca.pem")),
            "the path is percent-decoded like every other value"
        );
        assert_eq!(
            parses(&verify_ca.connection_string).get_ssl_mode(),
            SslMode::Require
        );

        let allow = normalize("postgresql://ro@db/relay?sslmode=allow");
        assert_eq!(
            allow.connection_string,
            "postgresql://ro@db/relay?sslmode=prefer"
        );
        assert_eq!(
            allow.ssl_mode_rewrite,
            Some(("sslmode=allow".to_owned(), "sslmode=prefer"))
        );
        assert_eq!(
            parses(&allow.connection_string).get_ssl_mode(),
            SslMode::Prefer
        );

        let legacy = normalize("postgres://ro@db/relay?requiressl=1");
        assert_eq!(
            legacy.connection_string,
            "postgres://ro@db/relay?sslmode=require"
        );
        let legacy_off = normalize("postgres://ro@db/relay?requiressl=0");
        assert_eq!(legacy_off.connection_string, "postgres://ro@db/relay");
        assert_eq!(legacy_off.dropped, ["requiressl"]);
    }

    #[test]
    fn strings_that_need_no_change_are_returned_verbatim() {
        for text in [
            "postgres://ro@localhost/relay",
            "postgres://ro:s3cret@localhost:5432/relay?sslmode=require&connect_timeout=5",
            "postgres://ro:p%40ss%3Fword@[::1]:5432/relay?sslmode=disable",
            // A raw `?` in the password does not start the query (tokio-postgres
            // ends the credentials at the first `@`).
            "postgres://ro:p?w@localhost/relay?sslmode=require",
            "host=127.0.0.1 user=ro dbname=relay sslmode=disable",
            "  host = db   password='s3 cret'\tsslmode=require\n",
            "postgres://ro@localhost/relay?",
        ] {
            let normalized = normalize(text);
            assert_eq!(normalized.connection_string, text, "{text:?}");
            assert_eq!(normalized.root_cert, None);
            assert!(normalized.dropped.is_empty());
            assert_eq!(normalized.ssl_mode_rewrite, None);
        }
    }

    #[test]
    fn libpq_only_keys_are_dropped_and_reported_by_key_only() {
        let normalized = normalize(
            "postgres://ro@db/relay?sslmode=require&sslcert=/c.pem&sslkey=/k.pem&sslpassword=hunter2&gssencmode=disable&target_session_attrs=read-only",
        );
        assert_eq!(
            normalized.connection_string,
            "postgres://ro@db/relay?sslmode=require&target_session_attrs=read-only"
        );
        assert_eq!(
            normalized.dropped,
            ["sslcert", "sslkey", "sslpassword", "gssencmode"]
        );
        assert!(
            !format!("{:?}", normalized.dropped).contains("hunter2"),
            "values of dropped keys are never kept"
        );
        assert_eq!(normalized.ssl_mode_rewrite, None);
        parses(&normalized.connection_string);

        let only_dropped = normalize("postgres://ro@db/relay?sslsni=1");
        assert_eq!(only_dropped.connection_string, "postgres://ro@db/relay");
        parses(&only_dropped.connection_string);
    }

    #[test]
    fn sslrootcert_system_means_the_platform_store() {
        let normalized = normalize("postgres://ro@db/relay?sslmode=verify-full&sslrootcert=system");
        assert_eq!(
            normalized.connection_string,
            "postgres://ro@db/relay?sslmode=require"
        );
        assert_eq!(normalized.root_cert, None);
        assert!(normalized.dropped.is_empty(), "nothing to warn about");
    }

    #[test]
    fn unknown_keys_and_unknown_sslmode_values_still_fail_in_the_parser() {
        let typo = normalize("postgres://ro@db/relay?sslmod=require");
        assert_eq!(
            typo.connection_string,
            "postgres://ro@db/relay?sslmod=require"
        );
        assert!(typo.connection_string.parse::<Config>().is_err());

        let bad_mode = normalize("postgres://ro@db/relay?sslmode=verify_full");
        assert_eq!(bad_mode.ssl_mode_rewrite, None);
        assert!(bad_mode.connection_string.parse::<Config>().is_err());

        let no_equals = normalize("postgres://ro@db/relay?sslmode");
        assert_eq!(
            no_equals.connection_string,
            "postgres://ro@db/relay?sslmode"
        );
        assert!(no_equals.connection_string.parse::<Config>().is_err());
    }

    #[test]
    fn key_value_syntax_is_rewritten_with_quotes_and_escapes_preserved() {
        let normalized = normalize(
            "host=db.internal port=6432 user=ro password='s3 cret' dbname=relay sslmode=verify-full sslrootcert='/etc/ssl/relay ca.pem' sslsni=1",
        );
        assert_eq!(
            normalized.connection_string,
            "host=db.internal port=6432 user=ro password='s3 cret' dbname=relay sslmode=require"
        );
        assert_eq!(
            normalized.root_cert.as_deref(),
            Some(Path::new("/etc/ssl/relay ca.pem"))
        );
        assert_eq!(normalized.dropped, ["sslsni"]);
        let config = parses(&normalized.connection_string);
        assert_eq!(config.get_ssl_mode(), SslMode::Require);
        assert_eq!(config.get_password(), Some(&b"s3 cret"[..]));
        assert_eq!(config.get_ports(), &[6432]);

        let escaped =
            normalize(r"host=db password='it\'s' sslrootcert=/etc/ssl/relay\ ca.pem requiressl=1");
        assert_eq!(
            escaped.connection_string,
            r"host=db password='it\'s' sslmode=require"
        );
        assert_eq!(
            escaped.root_cert.as_deref(),
            Some(Path::new("/etc/ssl/relay ca.pem")),
            "backslash escapes are resolved in the extracted path"
        );
        assert_eq!(
            parses(&escaped.connection_string).get_password(),
            Some(&b"it's"[..])
        );

        let spaced = normalize("host = db\n  sslmode = verify-ca");
        assert_eq!(spaced.connection_string, "host = db sslmode=require");
        assert_eq!(
            parses(&spaced.connection_string).get_ssl_mode(),
            SslMode::Require
        );
    }

    #[test]
    fn unparsable_key_value_input_is_left_to_the_parser() {
        for text in [
            "host=db sslmode='verify-full",
            "host=db sslmode=",
            "=db sslmode=verify-full",
            r"host=db sslmode='verify-full\",
        ] {
            let normalized = normalize(text);
            assert_eq!(normalized.connection_string, text, "{text:?}");
            assert_eq!(normalized.root_cert, None);
            assert!(normalized.dropped.is_empty());
        }
        // tokio-postgres silently stops at a missing keyword; everything else
        // above is an error there. Either way we did not touch the string.
        assert!("host=db sslmode='verify-full".parse::<Config>().is_err());
    }

    #[test]
    fn percent_decoding_matches_tokio_postgres() {
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("a%20b%2Fc"), "a b/c");
        assert_eq!(
            percent_decode("100%"),
            "100%",
            "trailing percent passes through"
        );
        assert_eq!(
            percent_decode("%zz%4"),
            "%zz%4",
            "invalid escapes pass through"
        );
        assert_eq!(percent_decode("a+b"), "a+b", "plus is not a space");
        assert_eq!(
            percent_decode("%FF"),
            "%FF",
            "non-UTF-8 output keeps the encoded text"
        );
    }
}
