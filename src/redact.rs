//! Hides end-user data and secrets in text before the daemon publishes it in
//! GitHub issues, pull requests and comments. Those bodies quote production:
//! exception messages, alert subjects, the evidence the coding tool saved and
//! its own prose. That text can carry client addresses, user agents, emails,
//! user ids and now and then a credential, and the repository may be public.
//!
//! Each rule marks the ranges it would hide, and the text is rewritten once at
//! the end. The rules run in a fixed order: secrets, sensitive fields,
//! patterns anywhere, then the operator's own patterns. A later rule never
//! cuts into a range an earlier one marked, so a secret is never half
//! replaced. Some later rules may take a wider range that holds earlier ones
//! whole: hiding a whole cookie header also hides the token inside it.
//!
//! Placeholders are numbered per kind in order of appearance, so a reader can
//! still see that two lines name the same client.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;

use regex::{Captures, Match, Regex};

const SECRET: &str = "[secret]";
const REDACTED: &str = "[redacted]";

/// What the operator can set under `redact:` in the config file.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RedactConfig {
    /// Also hide private, loopback and link-local addresses. Off by default:
    /// those are the operator's own infrastructure, not user data.
    pub private_ips: bool,
    /// More field names whose values are hidden, for example `channelName`.
    pub extra_keys: Vec<String>,
    /// Regular expressions. Every match is replaced with `[redacted]`.
    pub extra_patterns: Vec<String>,
    /// Literal values that are never hidden, such as your own load balancer's address.
    pub allow: Vec<String>,
}

impl RedactConfig {
    /// Fails with a readable message (naming the bad pattern) when an extra pattern does not compile.
    pub fn validate(&self) -> Result<(), String> {
        self.patterns().map(|_| ())
    }

    fn patterns(&self) -> Result<Vec<Regex>, String> {
        self.extra_patterns
            .iter()
            .map(|pattern| {
                Regex::new(pattern).map_err(|err| {
                    // A parse error spans several lines with a caret under the
                    // problem. The last line says what is wrong, which is
                    // enough in a config error.
                    let full = err.to_string();
                    let reason = full
                        .lines()
                        .map(str::trim)
                        .rfind(|line| !line.is_empty())
                        .unwrap_or("invalid")
                        .trim_start_matches("error: ")
                        .to_string();
                    format!(
                        "redact.extra_patterns: `{pattern}` is not a valid regular expression: {reason}"
                    )
                })
            })
            .collect()
    }
}

/// Hides user data and secrets. One scrubber is used for everything that goes into one
/// published body, so a value gets the same placeholder everywhere in it.
pub struct Scrubber {
    private_ips: bool,
    /// Normalized, see `normalize`.
    extra_keys: HashSet<String>,
    extra_patterns: Vec<Regex>,
    allow: HashSet<String>,
    /// Lowercase host names.
    keep_query_hosts: Vec<String>,
    /// The number each original value got, per category.
    numbers: HashMap<(Category, String), usize>,
    /// The last number given out, per category.
    issued: [usize; Category::COUNT],
    /// Replacements made, per category.
    counts: [usize; Category::COUNT],
}

impl Scrubber {
    /// `keep_query_hosts`: hosts (e.g. "cloud.tracewayapp.com", "github.com") whose URL query strings are kept.
    pub fn new(cfg: &RedactConfig, keep_query_hosts: &[String]) -> Result<Scrubber, String> {
        Ok(Scrubber {
            private_ips: cfg.private_ips,
            extra_keys: cfg
                .extra_keys
                .iter()
                .map(|key| normalize(key))
                .filter(|key| !key.is_empty())
                .collect(),
            extra_patterns: cfg.patterns()?,
            allow: cfg
                .allow
                .iter()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .collect(),
            keep_query_hosts: keep_query_hosts
                .iter()
                .map(|host| bare_host(host))
                .filter(|host| !host.is_empty())
                .collect(),
            numbers: HashMap::new(),
            issued: [0; Category::COUNT],
            counts: [0; Category::COUNT],
        })
    }

    /// Returns `text` with user data and secrets replaced by placeholders.
    /// Placeholders already in `text` are left as they are, so scrubbing
    /// twice changes nothing.
    pub fn scrub(&mut self, text: &str) -> String {
        let mut pass = Pass {
            text,
            allow: &self.allow,
            marks: Vec::new(),
        };
        pass.keep_placeholders();
        pass.hide_secrets();
        self.hide_fields(&mut pass);
        self.hide_patterns(&mut pass);
        for regex in &self.extra_patterns {
            for m in regex.find_iter(text) {
                pass.mark(
                    m.start(),
                    m.end(),
                    With::Fixed(Category::Other, REDACTED),
                    true,
                );
            }
        }
        let marks = pass.marks;
        self.render(text, marks)
    }

    /// How many values were hidden in total.
    pub fn total(&self) -> usize {
        self.counts.iter().sum()
    }

    /// e.g. "6 IP addresses, 3 user agents, 1 secret", None when nothing was hidden.
    pub fn summary(&self) -> Option<String> {
        let parts: Vec<String> = Category::ALL
            .iter()
            .filter_map(|&category| {
                let n = self.counts[category as usize];
                let (one, many) = category.nouns();
                (n > 0).then(|| format!("{n} {}", if n == 1 { one } else { many }))
            })
            .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }

    // ---------- rule 2: sensitive fields ----------

    fn hide_fields(&self, pass: &mut Pass) {
        let text = pass.text;
        let pairs: [(&Regex, bool); 6] = [
            (&RX.json_string, false),
            (&RX.python_string, false),
            (&RX.nested_string, false),
            (&RX.json_number, true),
            (&RX.python_number, true),
            (&RX.nested_number, true),
        ];
        for (regex, number) in pairs {
            for caps in regex.captures_iter(text) {
                let value = group(&caps, 2);
                self.hide_value(pass, &caps[1], value.start(), value.end(), number);
            }
        }
        // OpenTelemetry records request headers as lists of strings.
        for caps in RX.json_list.captures_iter(text) {
            let items = group(&caps, 2);
            for item in RX.json_item.captures_iter(items.as_str()) {
                let value = group(&item, 1);
                let start = items.start() + value.start();
                self.hide_value(pass, &caps[1], start, start + value.len(), false);
            }
        }
        // Each search starts again right after the `=`, so a pair inside a
        // value is seen too: `HEADERS=Authorization=Bearer abc`.
        let mut at = 0;
        while let Some(caps) = RX.key_value.captures_at(text, at) {
            at = group(&caps, 1).end() + 1;
            let value = caps
                .get(2)
                .or_else(|| caps.get(3))
                .or_else(|| caps.get(4))
                .expect("one of the value groups matched");
            // `Authorization=Bearer abc`, as in OTEL_EXPORTER_OTLP_HEADERS:
            // the value goes on past the space after the scheme word.
            let end = match RX.auth_scheme.find(&text[value.start()..]) {
                Some(scheme) if scheme.start() == 0 && caps.get(4).is_some() => {
                    value.start() + scheme.end()
                }
                _ => value.end(),
            };
            self.hide_value(pass, &caps[1], value.start(), end, false);
        }
        for caps in RX.header.captures_iter(text) {
            let (key, value) = (&caps[2], group(&caps, 3));
            // A lone word is prose ("Token: expired") unless it is one of
            // the single-word headers.
            let compound = key.contains(['-', '_', '.']);
            if !compound && !matches!(normalize(key).as_str(), "cookie" | "authorization") {
                continue;
            }
            // Indented lines are mostly code and YAML (`session_id: None,`),
            // so there only an HTTP header name such as `Set-Cookie` counts.
            let indented = !caps[1].is_empty();
            if indented && (key.starts_with(|c: char| c.is_ascii_lowercase()) || key.contains('_'))
            {
                continue;
            }
            // `Session::new()` is a Rust path, not a header.
            if !value.as_str().starts_with(':') {
                self.hide_value(pass, key, value.start(), value.end(), false);
            }
        }
        for caps in RX.nested_header.captures_iter(text) {
            let value = group(&caps, 2);
            if !value.as_str().starts_with(':') {
                self.hide_value(pass, &caps[1], value.start(), value.end(), false);
            }
        }
    }

    /// Hides the value at `start..end` when `key` names user data or a
    /// secret. `number` says the value is a bare JSON number.
    fn hide_value(&self, pass: &mut Pass, key: &str, start: usize, end: usize, number: bool) {
        let raw = &pass.text[start..end];
        let value = raw.trim();
        if value.is_empty() || looks_redacted(value) {
            return;
        }
        let Some(category) = self.category(key, number) else {
            return;
        };
        let start = start + (raw.len() - raw.trim_start().len());
        let end = start + value.len();
        let with = match category {
            Category::Ip => return self.hide_address_value(pass, start, end),
            Category::Email => With::Numbered(category, value.to_lowercase()),
            Category::UserAgent | Category::User => With::Numbered(category, value.to_string()),
            Category::Secret => With::Fixed(category, SECRET),
            _ => With::Fixed(Category::Other, REDACTED),
        };
        pass.mark(start, end, with, true);
    }

    /// An address field. A list of addresses (`X-Forwarded-For`) has each
    /// one hidden on its own, with the same rules as an address anywhere, so
    /// the operator's private hops and ports stay readable. Anything else
    /// in the field is hidden whole.
    fn hide_address_value(&self, pass: &mut Pass, start: usize, end: usize) {
        let text = pass.text;
        let value = &text[start..end];
        let mut found = Vec::new();
        for (offset, token) in split_list(value) {
            if let Some((len, ip, shown)) = address_in(token) {
                found.push((start + offset, start + offset + len, ip, shown));
            } else if !is_placeholder(token) {
                pass.mark(
                    start,
                    end,
                    With::Numbered(Category::Ip, value.to_string()),
                    true,
                );
                return;
            }
        }
        for (s, e, ip, shown) in found {
            self.hide_address(pass, s, e, ip, shown);
        }
    }

    fn category(&self, key: &str, number: bool) -> Option<Category> {
        let key = normalize(key);
        if key.is_empty() {
            return None;
        }
        let user = USER_KEYS.contains(&key.as_str());
        let extra = self.extra_keys.contains(&key);
        // A number under a secret key is a count, such as `input_tokens`.
        if number {
            return if user {
                Some(Category::User)
            } else if extra {
                Some(Category::Other)
            } else {
                None
            };
        }
        if is_secret_key(&key) {
            Some(Category::Secret)
        } else if key == "ip" || IP_KEY_ENDINGS.iter().any(|end| key.ends_with(end)) {
            Some(Category::Ip)
        } else if key.ends_with("useragent") || key.ends_with("useragentoriginal") {
            Some(Category::UserAgent)
        } else if key.contains("email") {
            Some(Category::Email)
        } else if user {
            Some(Category::User)
        } else if key.starts_with("httprequestheader") || extra {
            Some(Category::Other)
        } else {
            None
        }
    }

    // ---------- rule 3: patterns anywhere ----------

    fn hide_patterns(&self, pass: &mut Pass) {
        let text = pass.text;

        for m in RX.email.find_iter(text) {
            let (local, domain) = m.as_str().split_once('@').expect("an email has an @");
            // `git@github.com` is a clone address and `logo@2x.png` an image.
            if local.eq_ignore_ascii_case("git") || is_retina_name(domain) {
                continue;
            }
            let with = With::Numbered(Category::Email, m.as_str().to_lowercase());
            pass.mark(m.start(), m.end(), with, false);
        }

        for m in RX.dotted.find_iter(text) {
            let dotted = m.as_str();
            if dotted.split('.').count() != 4 {
                continue;
            }
            // `v1.2.3.4` is a version, `a.1.2.3.4` part of a longer name.
            if matches!(prev_char(text, m.start()), Some('v' | 'V' | '.')) {
                continue;
            }
            let after = &text[m.end()..];
            if after.starts_with('.') && after[1..].starts_with(|c: char| c.is_ascii_alphanumeric())
            {
                continue;
            }
            if let Ok(ip) = dotted.parse::<Ipv4Addr>() {
                self.hide_address(pass, m.start(), m.end(), IpAddr::V4(ip), dotted);
            }
        }

        for m in RX.ipv6.find_iter(text) {
            let start = m.start();
            let before = prev_char(text, start);
            // Part of a word, such as the `d::` in `std::net`.
            if before.is_some_and(is_word) || next_char(text, m.end()).is_some_and(is_word) {
                continue;
            }
            let candidate = trim_ipv6(m.as_str());
            // Times like `17:01:08` have neither `::` nor five groups. Code
            // paths like `dead::beef` have no digit.
            if !(candidate.contains("::") || candidate.matches(':').count() >= 4)
                || !candidate.bytes().any(|b| b.is_ascii_digit())
            {
                continue;
            }
            let Ok(ip) = candidate.parse::<Ipv6Addr>() else {
                continue;
            };
            // `::ffff:1.2.3.4` is an IPv4 address, which the rule above hid.
            if ip.to_ipv4_mapped().is_some() {
                continue;
            }
            let end = start + candidate.len();
            // `[2001:db8::1]:443` becomes `[ip-1]:443`, not `[[ip-1]]:443`.
            let (start, end) = if before == Some('[') && text[end..].starts_with(']') {
                (start - 1, end + 1)
            } else {
                (start, end)
            };
            self.hide_address(pass, start, end, IpAddr::V6(ip), candidate);
        }

        hide_user_agents(pass);
        hide_cards(pass);

        for caps in RX.url.captures_iter(text) {
            if !self.keeps_query(&caps[1]) {
                hide_query(pass, group(&caps, 2));
            }
        }
        for caps in RX.request_line.captures_iter(text) {
            hide_query(pass, group(&caps, 1));
        }
    }

    /// `start..end` holds `ip`, written as `shown`.
    fn hide_address(&self, pass: &mut Pass, start: usize, end: usize, ip: IpAddr, shown: &str) {
        let ip = canonical(ip);
        if (!self.private_ips && is_internal(ip)) || pass.allow.contains(shown) {
            return;
        }
        pass.mark(
            start,
            end,
            With::Numbered(Category::Ip, ip.to_string()),
            false,
        );
    }

    fn keeps_query(&self, authority: &str) -> bool {
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let host = match host.strip_prefix('[') {
            Some(rest) => rest.split(']').next().unwrap_or(rest),
            None => host.split(':').next().unwrap_or(host),
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.keep_query_hosts.iter().any(|keep| {
            host == *keep
                || host
                    .strip_suffix(keep.as_str())
                    .is_some_and(|rest| rest.ends_with('.'))
        })
    }

    // ---------- output ----------

    fn render(&mut self, text: &str, mut marks: Vec<Mark>) -> String {
        // Numbers follow the order in the text, not the order the rules ran.
        marks.sort_by_key(|mark| mark.start);
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        for mark in marks {
            let placeholder = match mark.with {
                With::Keep => continue,
                With::Fixed(category, placeholder) => {
                    self.counts[category as usize] += 1;
                    placeholder.to_string()
                }
                With::Numbered(category, value) => {
                    self.counts[category as usize] += 1;
                    let n = self.number(category, value);
                    format!("[{}-{n}]", category.label())
                }
            };
            out.push_str(&text[at..mark.start]);
            out.push_str(&placeholder);
            at = mark.end;
        }
        out.push_str(&text[at..]);
        out
    }

    fn number(&mut self, category: Category, value: String) -> usize {
        let issued = &mut self.issued[category as usize];
        *self.numbers.entry((category, value)).or_insert_with(|| {
            *issued += 1;
            *issued
        })
    }
}

/// A high-confidence secret still in `text`, by name ("private key", "JWT", "AWS access key",
/// "GitHub token", "Slack token", "API key"), for a last check before publishing. None when clean.
pub fn find_secret(text: &str) -> Option<&'static str> {
    RX.secrets
        .iter()
        .find(|rule| {
            rule.regex
                .find_iter(text)
                .any(|m| (rule.plausible)(m.as_str()))
        })
        .map(|rule| rule.name)
}

// ---------- categories and marks ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Category {
    Ip,
    Email,
    UserAgent,
    User,
    Secret,
    Card,
    Query,
    Other,
}

impl Category {
    const COUNT: usize = 8;
    /// The order of the summary.
    const ALL: [Category; Category::COUNT] = [
        Category::Ip,
        Category::Email,
        Category::UserAgent,
        Category::User,
        Category::Secret,
        Category::Card,
        Category::Query,
        Category::Other,
    ];

    fn nouns(self) -> (&'static str, &'static str) {
        match self {
            Category::Ip => ("IP address", "IP addresses"),
            Category::Email => ("email address", "email addresses"),
            Category::UserAgent => ("user agent", "user agents"),
            Category::User => ("user identifier", "user identifiers"),
            Category::Secret => ("secret", "secrets"),
            Category::Card => ("card number", "card numbers"),
            Category::Query => ("query value", "query values"),
            Category::Other => ("other value", "other values"),
        }
    }

    /// The name in a numbered placeholder such as `[ip-1]`.
    fn label(self) -> &'static str {
        match self {
            Category::Ip => "ip",
            Category::Email => "email",
            Category::UserAgent => "user-agent",
            Category::User => "user",
            Category::Secret => "secret",
            Category::Card => "card",
            Category::Query => "query",
            Category::Other => "redacted",
        }
    }
}

/// What goes in place of a marked range.
enum With {
    /// A placeholder that was in the text already. Kept, and not counted again.
    Keep,
    /// The same placeholder for every value, such as `[secret]`.
    Fixed(Category, &'static str),
    /// A numbered placeholder. The string is the value it stands for.
    Numbered(Category, String),
}

struct Mark {
    start: usize,
    end: usize,
    with: With,
}

/// The ranges one `scrub` call will replace.
struct Pass<'a> {
    text: &'a str,
    allow: &'a HashSet<String>,
    marks: Vec<Mark>,
}

impl Pass<'_> {
    /// Marks `start..end` unless its text is allowed or it clashes with an
    /// earlier mark. With `absorb` the range may hold earlier marks whole;
    /// they go, since the wider placeholder hides them too.
    fn mark(&mut self, start: usize, end: usize, with: With, absorb: bool) {
        if start >= end || self.allow.contains(&self.text[start..end]) {
            return;
        }
        for mark in &self.marks {
            let apart = mark.end <= start || end <= mark.start;
            let holds =
                start <= mark.start && mark.end <= end && (mark.start, mark.end) != (start, end);
            if !apart && !(absorb && holds) {
                return;
            }
        }
        if absorb {
            self.marks
                .retain(|mark| mark.end <= start || end <= mark.start);
        }
        self.marks.push(Mark { start, end, with });
    }

    fn keep_placeholders(&mut self) {
        for m in RX.placeholder.find_iter(self.text) {
            self.marks.push(Mark {
                start: m.start(),
                end: m.end(),
                with: With::Keep,
            });
        }
    }

    // ---------- rule 1: secrets ----------

    fn hide_secrets(&mut self) {
        let text = self.text;
        for rule in &RX.secrets {
            for m in rule.regex.find_iter(text) {
                if (rule.plausible)(m.as_str()) {
                    let with = With::Fixed(Category::Secret, rule.placeholder);
                    self.mark(m.start(), m.end(), with, false);
                }
            }
        }
        // The scheme word stays, so the reader still sees how the call
        // authenticated.
        for caps in RX.auth_scheme.captures_iter(text) {
            let token = group(&caps, 1);
            if looks_like_token(token.as_str()) {
                let with = With::Fixed(Category::Secret, SECRET);
                self.mark(token.start(), token.end(), with, false);
            }
        }
        // `postgres://app:pw@db:5432` shows up in connection errors.
        for caps in RX.url_password.captures_iter(text) {
            let password = group(&caps, 1);
            if !looks_redacted(password.as_str()) {
                let with = With::Fixed(Category::Secret, SECRET);
                self.mark(password.start(), password.end(), with, false);
            }
        }
    }
}

fn hide_user_agents(pass: &mut Pass) {
    let text = pass.text;
    for m in RX.user_agent.find_iter(text) {
        // A user agent never holds these, so they end it: the closing quote
        // of a string, a Markdown table cell or code span, or the line.
        let quote = prev_char(text, m.start()).filter(|&c| c == '\'');
        let rest = &text[m.start()..];
        let len = rest
            .find(|c: char| {
                matches!(c, '"' | '\\' | '`' | '|' | '<' | '>' | '\r' | '\n') || Some(c) == quote
            })
            .unwrap_or(rest.len());
        let agent = rest[..len].trim_end();
        let with = With::Numbered(Category::UserAgent, agent.to_string());
        pass.mark(m.start(), m.start() + agent.len(), with, true);
    }
}

fn hide_cards(pass: &mut Pass) {
    let text = pass.text;
    for m in RX.card.find_iter(text) {
        // Skip digits that belong to something longer: a word, a decimal
        // fraction, a phone number with its `+`.
        if prev_char(text, m.start()).is_some_and(|c| is_word(c) || matches!(c, '.' | '-' | '+')) {
            continue;
        }
        let after = &text[m.end()..];
        if after.starts_with(is_word)
            || (after.starts_with(['.', ','])
                && after[1..].starts_with(|c: char| c.is_ascii_digit()))
        {
            continue;
        }
        // A card may sit between other numbers in one run, as in
        // `4111 1111 1111 1111 2026`. Try each run of groups, longest first.
        let mut groups = Vec::new();
        let mut begin = None;
        for (i, b) in m.as_str().bytes().enumerate() {
            match (b.is_ascii_digit(), begin) {
                (true, None) => begin = Some(i),
                (false, Some(s)) => {
                    groups.push((m.start() + s, m.start() + i));
                    begin = None;
                }
                _ => {}
            }
        }
        if let Some(s) = begin {
            groups.push((m.start() + s, m.end()));
        }
        let mut i = 0;
        while i < groups.len() {
            // Groups have three digits or more, so six of them pass 19.
            let last = (i..groups.len().min(i + 6))
                .rev()
                .find(|&j| is_card_number(&text[groups[i].0..groups[j].1]));
            match last {
                Some(j) => {
                    let with = With::Fixed(Category::Card, "[card]");
                    pass.mark(groups[i].0, groups[j].1, with, false);
                    i = j + 1;
                }
                None => i += 1,
            }
        }
    }
}

/// Replaces every value in a query string and keeps the names.
fn hide_query(pass: &mut Pass, query: Match) {
    let mut at = query.start();
    for part in query.as_str().split('&') {
        if let Some(eq) = part.find('=') {
            let value = &part[eq + 1..];
            if !value.is_empty() && !looks_redacted(value) {
                let start = at + eq + 1;
                let with = With::Fixed(Category::Query, REDACTED);
                pass.mark(start, start + value.len(), with, true);
            }
        }
        at += part.len() + 1;
    }
}

// ---------- keys ----------

/// Keys are compared without case and without `_`, `-` and `.`, so
/// `client_ip`, `clientIP` and `client.ip` are one key.
fn normalize(key: &str) -> String {
    key.chars()
        .filter(|c| !matches!(c, '_' | '-' | '.'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// `connectingip` is Cloudflare's `CF-Connecting-IP`.
const IP_KEY_ENDINGS: [&str; 11] = [
    "clientip",
    "remoteaddr",
    "remoteaddress",
    "forwardedfor",
    "realip",
    "ipaddress",
    "sourceip",
    "clientaddress",
    "peeraddress",
    "peerip",
    "connectingip",
];

const USER_KEYS: [&str; 13] = [
    "userid",
    "username",
    "enduserid",
    "login",
    "fullname",
    "firstname",
    "lastname",
    "displayname",
    "phone",
    "phonenumber",
    "postalcode",
    "zipcode",
    "streetaddress",
];

const SECRET_KEY_PARTS: [&str; 9] = [
    "password",
    "passwd",
    "secret",
    "apikey",
    "authorization",
    "cookie",
    "csrf",
    "credential",
    "privatekey",
];

fn is_secret_key(key: &str) -> bool {
    // Every `...token` key, so `authToken` and `X-Auth-Token` count too.
    // Counts like `input_tokens` end in `tokens` and are numbers anyway.
    SECRET_KEY_PARTS.iter().any(|part| key.contains(part))
        || key.ends_with("token")
        || key == "sessionid"
        || key == "session"
}

// ---------- small helpers ----------

fn group<'t>(caps: &Captures<'t>, i: usize) -> Match<'t> {
    caps.get(i).expect("the pattern always sets this group")
}

fn prev_char(text: &str, at: usize) -> Option<char> {
    text[..at].chars().next_back()
}

fn next_char(text: &str, at: usize) -> Option<char> {
    text[at..].chars().next()
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A value hidden before, by this module or another tool: `[ip-1]`,
/// `[REDACTED]`, `[Filtered]`.
fn looks_redacted(value: &str) -> bool {
    value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|inner| {
            inner.starts_with(|c: char| c.is_ascii_alphabetic())
                && inner
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
        })
}

/// One of this module's placeholders, maybe with a port: `[ip-1]:9440`.
fn is_placeholder(token: &str) -> bool {
    let token = match token.rsplit_once(':') {
        Some((head, port)) if is_port(port) => head,
        _ => token,
    };
    RX.placeholder
        .find(token)
        .is_some_and(|m| m.start() == 0 && m.end() == token.len())
}

fn is_port(text: &str) -> bool {
    !text.is_empty() && text.len() <= 5 && text.bytes().all(|b| b.is_ascii_digit())
}

/// Entries of a list such as `1.2.3.4, 10.0.0.1`, with their offsets.
fn split_list(value: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut begin = None;
    for (i, c) in value.char_indices() {
        let separator = c == ',' || c.is_whitespace();
        match (separator, begin) {
            (true, Some(b)) => {
                out.push((b, &value[b..i]));
                begin = None;
            }
            (false, None) => begin = Some(i),
            _ => {}
        }
    }
    if let Some(b) = begin {
        out.push((b, &value[b..]));
    }
    out
}

/// The address at the start of one list entry: `1.2.3.4`, `1.2.3.4:80`,
/// `2001:db8::1` or `[2001:db8::1]:443`. Gives the length to hide (brackets
/// in, port out), the address, and the address as written.
fn address_in(token: &str) -> Option<(usize, IpAddr, &str)> {
    if let Some(rest) = token.strip_prefix('[') {
        let close = rest.find(']')?;
        let port = &rest[close + 1..];
        if !(port.is_empty() || port.strip_prefix(':').is_some_and(is_port)) {
            return None;
        }
        let inner = &rest[..close];
        let ip = inner.parse::<Ipv6Addr>().ok()?;
        return Some((close + 2, IpAddr::V6(ip), inner));
    }
    if let Ok(ip) = token.parse::<IpAddr>() {
        return Some((token.len(), ip, token));
    }
    let (host, port) = token.rsplit_once(':')?;
    if !is_port(port) {
        return None;
    }
    let ip = host.parse::<Ipv4Addr>().ok()?;
    Some((host.len(), IpAddr::V4(ip), host))
}

/// An IPv4 address written as IPv6 counts as the IPv4 address, so it gets
/// the same placeholder.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// The operator's own networks rather than an end user's address.
fn is_internal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_unspecified()
                || a.is_broadcast()
        }
        IpAddr::V6(a) => {
            a.is_loopback()
                || a.is_unique_local()
                || a.is_unicast_link_local()
                || a.is_unspecified()
        }
    }
}

/// Drops sentence punctuation after an IPv6 candidate, but keeps the `::`
/// that ends `2001:db8::`.
fn trim_ipv6(raw: &str) -> &str {
    let trimmed = raw.trim_end_matches('.');
    match trimmed.strip_suffix(':') {
        Some(rest) if !trimmed.ends_with("::") => rest.trim_end_matches('.'),
        _ => trimmed,
    }
}

/// `2x.png` in `logo@2x.png`.
fn is_retina_name(domain: &str) -> bool {
    let digits = domain.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && domain[digits..].starts_with("x.")
}

fn is_card_number(text: &str) -> bool {
    let digits: Vec<u32> = text
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| u32::from(b - b'0'))
        .collect();
    (13..=19).contains(&digits.len()) && (2..=6).contains(&digits[0]) && luhn(&digits)
}

fn luhn(digits: &[u32]) -> bool {
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| match (i % 2, d * 2) {
            (0, _) => d,
            (_, doubled) if doubled > 9 => doubled - 9,
            (_, doubled) => doubled,
        })
        .sum();
    sum.is_multiple_of(10)
}

/// Tells a credential after `Bearer` or `Basic` from prose such as "the
/// Bearer token" or "Basic authentication".
fn looks_like_token(token: &str) -> bool {
    let inner_upper = token.bytes().skip(1).filter(u8::is_ascii_uppercase).count();
    token.len() >= 8 && (has_digit(token) || inner_upper >= 2 || token.len() >= 24)
}

fn has_digit(text: &str) -> bool {
    text.bytes().any(|b| b.is_ascii_digit())
}

fn any_match(_: &str) -> bool {
    true
}

fn bare_host(host: &str) -> String {
    let host = host.trim();
    let host = host.split_once("://").map_or(host, |(_, rest)| rest);
    let host = host.split(['/', '?', '#']).next().unwrap_or(host);
    host.trim_end_matches('.').to_ascii_lowercase()
}

// ---------- patterns ----------

struct SecretRule {
    name: &'static str,
    placeholder: &'static str,
    regex: Regex,
    /// A last check on a match, for prefixes that also start ordinary words.
    plausible: fn(&str) -> bool,
}

struct Detectors {
    /// The placeholders this module writes, so a second pass leaves them be.
    placeholder: Regex,
    secrets: Vec<SecretRule>,
    auth_scheme: Regex,
    url_password: Regex,
    json_string: Regex,
    json_number: Regex,
    json_list: Regex,
    json_item: Regex,
    python_string: Regex,
    python_number: Regex,
    /// JSON inside a JSON string, as in a log line's body: `\"key\":\"value\"`.
    nested_string: Regex,
    nested_number: Regex,
    key_value: Regex,
    header: Regex,
    /// A header inside a JSON string that holds a raw request.
    nested_header: Regex,
    email: Regex,
    dotted: Regex,
    ipv6: Regex,
    user_agent: Regex,
    card: Regex,
    url: Regex,
    request_line: Regex,
}

fn rx(pattern: &str) -> Regex {
    Regex::new(pattern).expect("built-in pattern compiles")
}

fn secret(
    name: &'static str,
    placeholder: &'static str,
    pattern: &str,
    plausible: fn(&str) -> bool,
) -> SecretRule {
    SecretRule {
        name,
        placeholder,
        regex: rx(pattern),
        plausible,
    }
}

static RX: LazyLock<Detectors> = LazyLock::new(|| Detectors {
    placeholder: rx(
        r"\[(?:(?:ip|email|user-agent|user)-\d+|secret|redacted|card|jwt|private-key)\]",
    ),
    secrets: vec![
        secret(
            "private key",
            "[private-key]",
            r"(?s)-----BEGIN[A-Z0-9 ]* PRIVATE KEY(?: BLOCK)?-----.*?-----END[A-Z0-9 ]* PRIVATE KEY(?: BLOCK)?-----",
            any_match,
        ),
        // A key cut off before its END line, as in a truncated log line.
        secret(
            "private key",
            "[private-key]",
            r"-----BEGIN[A-Z0-9 ]* PRIVATE KEY(?: BLOCK)?-----(?:(?:[ \t\r\n]|\\[rn])*[A-Za-z0-9+/=]{16,})+",
            any_match,
        ),
        secret(
            "JWT",
            "[jwt]",
            r"\beyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+",
            any_match,
        ),
        secret(
            "GitHub token",
            SECRET,
            r"\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{20,})",
            any_match,
        ),
        secret(
            "AWS access key",
            SECRET,
            r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b",
            any_match,
        ),
        secret(
            "Slack token",
            SECRET,
            r"\bxox[abprs]-[A-Za-z0-9\-]{10,}",
            any_match,
        ),
        // A digit tells a key from a name like `sk-learn-preprocessing-pipeline`.
        secret(
            "API key",
            SECRET,
            r"\bsk(?:-|_live_|_test_)[A-Za-z0-9_\-]{20,}",
            has_digit,
        ),
    ],
    auth_scheme: rx(r"\b(?:Bearer|bearer|Basic)[ \t]+([A-Za-z0-9\-._~+/]+=*)"),
    url_password: rx(r#"\b[A-Za-z][A-Za-z0-9+.\-]*://[^\s/?#@:"'<>`]+:([^\s/?#@"'<>`]+)@"#),
    json_string: rx(r#""((?:[^"\\\n]|\\.)*)"\s*:\s*"((?:[^"\\\n]|\\.)*)""#),
    json_number: rx(r#""((?:[^"\\\n]|\\.)*)"\s*:\s*(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)\b"#),
    json_list: rx(r#""((?:[^"\\\n]|\\.)*)"\s*:\s*\[((?:\s*"(?:[^"\\\n]|\\.)*"\s*,?)+)\s*\]"#),
    json_item: rx(r#""((?:[^"\\\n]|\\.)*)""#),
    python_string: rx(r#"'((?:[^'\\\n]|\\.)*)'\s*:\s*'((?:[^'\\\n]|\\.)*)'"#),
    python_number: rx(r#"'((?:[^'\\\n]|\\.)*)'\s*:\s*(-?\d+(?:\.\d+)?)\b"#),
    nested_string: rx(
        r#"\\"([^"\\\n]+)\\"\s*:\s*\\"((?:[^"\\\n]|\\\\\\"|\\\\\\\\|\\\\[^"\\])*)\\""#,
    ),
    nested_number: rx(r#"\\"([^"\\\n]+)\\"\s*:\s*(-?\d+(?:\.\d+)?)\b"#),
    key_value: rx(r#"([A-Za-z0-9_.\-]+)=(?:"([^"\n]*)"|'([^'\n]*)'|([^\s&;,"'`<>()\[\]{}|\\]+))"#),
    // `>` and `<` start the request and response lines of `curl -v`.
    header: rx(r"(?m)^([ \t]*)(?:[<>][ \t]*)?([A-Za-z][A-Za-z0-9_.\-]*)[ \t]*:[ \t]*([^\r\n]*)"),
    nested_header: rx(r#"\\n([A-Za-z][A-Za-z0-9_.\-]*)[ \t]*:[ \t]*((?:[^"\\\r\n]|\\[^rn])*)"#),
    email: rx(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9\-]+(?:\.[A-Za-z0-9\-]+)*\.[A-Za-z]{2,}\b"),
    dotted: rx(r"\d+(?:\.\d+)+"),
    ipv6: rx(r"[0-9A-Fa-f.]*:[0-9A-Fa-f.]*:[0-9A-Fa-f:.]*"),
    // Bing's crawler leaves out the parenthesis after the version.
    user_agent: rx(r"Mozilla/5\.0 (?:\(|AppleWebKit/)"),
    // Groups of three to six digits, so dates (`2026-12-08`) and phone
    // numbers (`555-123-4567`) never line up as one long number.
    card: rx(r"\d{3,6}(?:[ \-]\d{3,6})+|\d{13,19}"),
    url: rx(r#"(?i)\bhttps?://([^\s/?#"'<>`|\\]+)[^\s?#"'<>`|\\]*\?([^\s#"'<>`|\\)]*)"#),
    request_line: rx(
        r#"\b(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS|CONNECT|TRACE)[ \t]+/[^\s?#"'<>`|\\]*\?([^\s#"'<>`|\\)]*)"#,
    ),
});

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["cloud.tracewayapp.com".into(), "github.com".into()]
    }

    fn scrubber() -> Scrubber {
        Scrubber::new(&RedactConfig::default(), &hosts()).unwrap()
    }

    fn with(cfg: RedactConfig) -> Scrubber {
        Scrubber::new(&cfg, &hosts()).unwrap()
    }

    fn scrub(text: &str) -> String {
        scrubber().scrub(text)
    }

    // Test secrets are built from pieces, so secret scanners on the
    // repository do not flag this file.
    fn pem() -> String {
        [
            "-----BEGIN RSA PRIV",
            "ATE KEY-----\nMIIEowIBAAKCAQEA0Z3VS5JJcds3xfn/ygWyF8PbnGy0AHB7MaGBir/JXHFOqX3e\n",
            "4f9TcRiEavXv1jOgJsWEXamPLEXmEjU9P3KpFeNLDZ5u0Rv6Ab4w7q6Tg7UAQ8wD\n",
            "-----END RSA PRIV",
            "ATE KEY-----",
        ]
        .concat()
    }

    fn jwt() -> String {
        [
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            ".eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4ifQ",
            ".SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
        ]
        .concat()
    }

    fn github_token() -> String {
        ["ghp", "_R4nd0mT0k3nF0rT3st1ngOnly0123456789"].concat()
    }

    fn github_pat() -> String {
        [
            "github",
            "_pat_",
            "11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz0123",
        ]
        .concat()
    }

    fn aws_key() -> String {
        ["AKIA", "IOSFODNN7EXAMPLE"].concat()
    }

    fn slack_token() -> String {
        [
            "xox",
            "b-",
            "123456789012-1234567890123-AbCdEfGhIjKlMnOpQrStUvWx",
        ]
        .concat()
    }

    fn openai_key() -> String {
        ["sk", "-proj-", "Abc123Def456Ghi789Jkl012"].concat()
    }

    fn stripe_key() -> String {
        ["sk", "_live_", "51Hc0Ffake0Key0For0Tests0"].concat()
    }

    fn anthropic_key() -> String {
        ["sk", "-ant-", "api03-AbCdEf0123456789-xyz"].concat()
    }

    /// Everything the module must leave alone, as one report.
    const MUST_SURVIVE: &str = r##"## What happened

`POST /api/otel/v1/logs` got slow at 17:01:08 UTC (2026-12-08T17:01:08Z). The p99 rose to 4,999.8 ms and the slowest call took 27983141605 ns.

| Endpoint | Calls | p99 | Last seen |
| --- | ---: | ---: | --- |
| `POST /api/otel/v1/logs` | 374 | 4,999.8 ms | 2026-12-08T17:01:08Z |
| `GET /api/issues` | 12 | 30.5 ms | 12:30 |

ClickHouse reported 374 DelayedInserts while all 192 ingest slots were busy.

## Cause

Issue `927eb0316311e138` (endpoint ed0f0e54-c18f-51ae-8980-e04e4599414f) starts in `ingest/writer.go:185` and path/to/file.go:185, which hold a connection while they wait. It began with release 1.4.2, which moved from v2.0.11 to clickhouse-go v2.42.

Commit 0adde93 (0adde93f4c1b8e2d7a6f5e4d3c2b1a0f9e8d7c6b) is the first bad one, 8e59226 is fine. The fix uses `std::net::Ipv6Addr` and `crate::report::one_line`.

<details>
<summary>Evidence</summary>

```json
{"endpoint":{"id":"ed0f0e54-c18f-51ae-8980-e04e4599414f","endpoint":"POST /api/otel/v1/logs","duration":27983141605,"recordedAt":"2026-12-07T15:30:06.785938Z","statusCode":200,"bodySize":0},"usage":{"input_tokens":10,"output_tokens":2048}}
```

The collector listens on 127.0.0.1:9000, [::1]:9000 and 10.0.4.17:9440.

</details>

Run `go test ./...` and `cargo test --offline`, clone git@github.com:tracewayapp/traceway.git, then see https://cloud.tracewayapp.com/issues/927eb0316311e138?projectId=6c26de62-38ad-41bb-8012-74f212d2b7c1 and https://github.com/tracewayapp/traceway/pulls?q=is%3Aopen.
"##;

    #[test]
    fn clickhouse_error_hides_the_public_host_only() {
        let line = "*fmt.wrapError: failed to compute SLO 1 (endpoint): handshake: failed to read \
                    packet from 98.86.4.131:9440 (conn_id=590, auth_db=traceway): read: read tcp \
                    172.31.39.42:52514->98.86.4.131:9440: i/o timeout";
        let mut s = scrubber();
        assert_eq!(
            s.scrub(line),
            "*fmt.wrapError: failed to compute SLO 1 (endpoint): handshake: failed to read \
             packet from [ip-1]:9440 (conn_id=590, auth_db=traceway): read: read tcp \
             172.31.39.42:52514->[ip-1]:9440: i/o timeout"
        );
        assert_eq!(s.summary().as_deref(), Some("2 IP addresses"));
    }

    #[test]
    fn endpoint_row_hides_the_client_ip() {
        let row = r#"{"endpoint":{"id":"ed0f0e54-c18f-51ae-8980-e04e4599414f","endpoint":"POST /api/otel/v1/logs","duration":27983141605,"recordedAt":"2026-12-07T15:30:06.785938Z","statusCode":200,"bodySize":0,"clientIP":"35.161.72.27"}}"#;
        assert_eq!(
            scrub(row),
            r#"{"endpoint":{"id":"ed0f0e54-c18f-51ae-8980-e04e4599414f","endpoint":"POST /api/otel/v1/logs","duration":27983141605,"recordedAt":"2026-12-07T15:30:06.785938Z","statusCode":200,"bodySize":0,"clientIP":"[ip-1]"}}"#
        );
    }

    #[test]
    fn crawler_row_hides_ip_and_user_agent() {
        let row = r#""client_ip": "207.46.13.14", "user_agent": "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko; compatible; bingbot/2.0; +http://www.bing.com/bingbot.htm) Chrome/116.0.1938.76 Safari/537.36""#;
        let mut s = scrubber();
        assert_eq!(
            s.scrub(row),
            r#""client_ip": "[ip-1]", "user_agent": "[user-agent-1]""#
        );
        assert_eq!(s.summary().as_deref(), Some("1 IP address, 1 user agent"));
        // The same agent in a plain log line, without a key.
        let log = "207.46.13.14 - - \"GET / HTTP/1.1\" 200 \"Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko; compatible; bingbot/2.0; +http://www.bing.com/bingbot.htm) Chrome/116.0.1938.76 Safari/537.36\"";
        assert_eq!(
            s.scrub(log),
            "[ip-1] - - \"GET / HTTP/1.1\" 200 \"[user-agent-1]\""
        );
    }

    #[test]
    fn cloudflare_edge_addresses_are_hidden() {
        let rows = r#"{"clientIP":"172.71.98.10"}
{"clientIP":"141.101.76.73"}
{"clientIP":"172.71.98.10"}"#;
        assert_eq!(
            scrub(rows),
            r#"{"clientIP":"[ip-1]"}
{"clientIP":"[ip-2]"}
{"clientIP":"[ip-1]"}"#
        );
    }

    #[test]
    fn ordinary_report_text_is_untouched() {
        let mut s = scrubber();
        assert_eq!(s.scrub(MUST_SURVIVE), MUST_SURVIVE);
        assert_eq!(s.total(), 0);
        assert_eq!(s.summary(), None);
        assert_eq!(find_secret(MUST_SURVIVE), None);
    }

    #[test]
    fn placeholders_are_stable_across_calls() {
        let mut s = scrubber();
        assert_eq!(s.scrub("from 98.86.4.131"), "from [ip-1]");
        assert_eq!(
            s.scrub("from 35.161.72.27 and 98.86.4.131, mail Bob@Example.com"),
            "from [ip-2] and [ip-1], mail [email-1]"
        );
        assert_eq!(
            s.scrub(r#"{"email": "bob@example.com", "client_ip": "35.161.72.27"}"#),
            r#"{"email": "[email-1]", "client_ip": "[ip-2]"}"#
        );
        assert_eq!(s.total(), 6);
    }

    #[test]
    fn numbers_follow_the_text_not_the_rules() {
        // The field rule runs first, but 2.2.2.2 comes first in the text.
        assert_eq!(
            scrub(r#"from 2.2.2.2: {"client_ip": "3.3.3.3"}"#),
            r#"from [ip-1]: {"client_ip": "[ip-2]"}"#
        );
    }

    fn mixed() -> String {
        [
            r#"{"client_ip": "98.86.4.131:443", "x_forwarded_for": "35.161.72.27, 10.0.0.1", "ip": "unknown"}"#,
            "\nfailed for alice@example.com from [2600:1f18:24e6:b900::5]:443 and 141.101.76.73",
            "\nCookie: session=abc; theme=dark",
            "\nAuthorization: Bearer abc123def456ghi789",
            "\nIP: 52.20.30.40:8080",
            "\nuser_id=42 password=hunter2 token=\"x y\"",
            "\nGET /search?q=alice&page=2 HTTP/1.1 https://example.com/a?b=c#d",
            "\nua 'Mozilla/5.0 (X11; Linux x86_64) Firefox/120.0' card 4111 1111 1111 1111",
            r#"
"body": "{\"user_id\":42,\"password\":\"p\\\"w\"}""#,
            "\npostgres://app:s3cr3t@db.internal:5432/app",
            &format!("\nkeys {} {} {}", jwt(), github_token(), pem()),
        ]
        .concat()
    }

    #[test]
    fn scrubbing_twice_changes_nothing() {
        let once = scrub(&mixed());
        assert_eq!(scrub(&once), once);

        let mut s = scrubber();
        let once = s.scrub(&mixed());
        let total = s.total();
        assert_eq!(s.scrub(&once), once);
        assert_eq!(s.total(), total, "a second pass hides nothing new");
        assert_eq!(s.scrub(&mixed()), once);
        assert_eq!(find_secret(&once), None);
    }

    #[test]
    fn allowed_values_are_kept_by_every_rule() {
        let mut s = with(RedactConfig {
            allow: vec!["98.86.4.131".into(), "ops@example.com".into()],
            ..Default::default()
        });
        assert_eq!(
            s.scrub(r#"98.86.4.131 ops@example.com 35.161.72.27 {"client_ip": "98.86.4.131:9440", "email": "ops@example.com"}"#),
            r#"98.86.4.131 ops@example.com [ip-1] {"client_ip": "98.86.4.131:9440", "email": "ops@example.com"}"#
        );
    }

    #[test]
    fn private_addresses_are_kept_unless_asked() {
        let text = r#"172.31.39.42:52514 10.0.0.1 127.0.0.1 169.254.169.254 ::1 fe80::1 fd00::1 {"client_ip": "192.168.1.5"}"#;
        assert_eq!(scrub(text), text);
        assert_eq!(
            with(RedactConfig {
                private_ips: true,
                ..Default::default()
            })
            .scrub(text),
            r#"[ip-1]:52514 [ip-2] [ip-3] [ip-4] [ip-5] [ip-6] [ip-7] {"client_ip": "[ip-8]"}"#
        );
    }

    #[test]
    fn extra_keys_and_patterns_are_hidden() {
        let mut s = with(RedactConfig {
            extra_keys: vec!["channelName".into(), "tenant_id".into()],
            extra_patterns: vec![r"ORD-\d{6}".into()],
            ..Default::default()
        });
        assert_eq!(
            s.scrub(r#"{"channel_name": "general", "channelName": "ops", "tenantId": 7} channelname=x order ORD-123456"#),
            r#"{"channel_name": "[redacted]", "channelName": "[redacted]", "tenantId": [redacted]} channelname=[redacted] order [redacted]"#
        );
        assert_eq!(s.summary().as_deref(), Some("5 other values"));
    }

    #[test]
    fn a_bad_extra_pattern_fails_with_its_text() {
        let cfg = RedactConfig {
            extra_patterns: vec!["ok".into(), "(unclosed".into()],
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("`(unclosed`"), "{err}");
        assert!(err.contains("unclosed group"), "{err}");
        assert!(!err.contains('\n'), "{err}");
        assert_eq!(Scrubber::new(&cfg, &[]).err(), Some(err));
        assert!(RedactConfig::default().validate().is_ok());
    }

    #[test]
    fn every_secret_detector_scrubs_and_is_found() {
        let cases = [
            (pem(), "[private-key]", "private key"),
            (
                // Cut off before its END line.
                [
                    "-----BEGIN PRIV",
                    "ATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\\nBKcwggSjAgEAAoIBAQC7",
                ]
                .concat(),
                "[private-key]",
                "private key",
            ),
            (jwt(), "[jwt]", "JWT"),
            (github_token(), "[secret]", "GitHub token"),
            (github_pat(), "[secret]", "GitHub token"),
            (aws_key(), "[secret]", "AWS access key"),
            (slack_token(), "[secret]", "Slack token"),
            (openai_key(), "[secret]", "API key"),
            (stripe_key(), "[secret]", "API key"),
            (anthropic_key(), "[secret]", "API key"),
        ];
        for (value, placeholder, name) in cases {
            let text = format!("leaked ({value}) here");
            assert_eq!(find_secret(&text), Some(name), "{value}");
            let mut s = scrubber();
            assert_eq!(
                s.scrub(&text),
                format!("leaked ({placeholder}) here"),
                "{value}"
            );
            assert_eq!(s.summary().as_deref(), Some("1 secret"));
        }
        // A secret that fills a sensitive field keeps its own placeholder.
        let mut s = scrubber();
        let text = format!(r#"{{"private_key": "{}"}}"#, pem().replace('\n', "\\n"));
        assert_eq!(s.scrub(&text), r#"{"private_key": "[private-key]"}"#);
        // One inside a longer value is hidden once, with the rest of it.
        let text = format!(r#"{{"cookie": "theme=dark; jwt={}"}}"#, jwt());
        assert_eq!(s.scrub(&text), r#"{"cookie": "[secret]"}"#);
        assert_eq!(s.total(), 2);
    }

    #[test]
    fn auth_schemes_keep_the_word_and_hide_the_token() {
        assert_eq!(
            scrub(
                r#"curl -H "Authorization: Bearer abc123def456ghi789" -H "X: Basic dXNlcjpwYXNzd29yZA==""#
            ),
            r#"curl -H "Authorization: Bearer [secret]" -H "X: Basic [secret]""#
        );
        assert_eq!(
            scrub(&format!("Bearer {}", jwt())),
            "Bearer [jwt]",
            "the JWT rule ran first and the scheme rule leaves it whole"
        );
        let prose = "The Bearer token is missing, so Basic authentication failed.";
        assert_eq!(scrub(prose), prose);
    }

    #[test]
    fn passwords_in_connection_urls_are_hidden() {
        assert_eq!(
            scrub("dial postgres://app:s3cr3t@db.internal:5432/app: refused"),
            "dial postgres://app:[secret]@db.internal:5432/app: refused"
        );
    }

    #[test]
    fn sensitive_fields_keep_their_keys() {
        let mut s = scrubber();
        assert_eq!(
            s.scrub(r#"{"email": "Alice@Example.com", "user_id": 4821, "username": "alice", "password": "a\"b", "note": "say \"hi\"", "input_tokens": 10, "session": "abc", "authToken": "opaque", "user_agent.original": "curl/8.4.0"}"#),
            r#"{"email": "[email-1]", "user_id": [user-1], "username": "[user-2]", "password": "[secret]", "note": "say \"hi\"", "input_tokens": 10, "session": "[secret]", "authToken": "[secret]", "user_agent.original": "[user-agent-1]"}"#
        );
        assert_eq!(s.scrub("mail alice@example.com"), "mail [email-1]");
    }

    #[test]
    fn nested_and_python_and_list_fields() {
        assert_eq!(
            scrub(r#"{"body": "{\"user_id\":42,\"password\":\"p\\\"w\",\"page\":2}"}"#),
            r#"{"body": "{\"user_id\":[user-1],\"password\":\"[secret]\",\"page\":2}"}"#
        );
        assert_eq!(
            scrub("{'email': 'bob@example.com', 'user_id': 7, 'count': 3}"),
            "{'email': '[email-1]', 'user_id': [user-1], 'count': 3}"
        );
        assert_eq!(
            scrub(
                r#"{"http.request.header.x_forwarded_for": ["98.86.4.131"], "http.request.header.cookie": ["a=b"], "http.request.header.accept": ["*/*"]}"#
            ),
            r#"{"http.request.header.x_forwarded_for": ["[ip-1]"], "http.request.header.cookie": ["[secret]"], "http.request.header.accept": ["[redacted]"]}"#
        );
        assert_eq!(
            scrub(r#"{"raw": "GET / HTTP/1.1\r\nCookie: a=b; c=d\r\nHost: x"}"#),
            r#"{"raw": "GET / HTTP/1.1\r\nCookie: [secret]\r\nHost: x"}"#
        );
    }

    #[test]
    fn key_value_and_header_lines() {
        assert_eq!(
            scrub(r#"user_id=42 password=hunter2 email=bob@example.com token="x y" max_tokens=10"#),
            r#"user_id=[user-1] password=[secret] email=[email-1] token="[secret]" max_tokens=10"#
        );
        let mut s = scrubber();
        assert_eq!(
            s.scrub("Cookie: session=abc; theme=dark\n> Authorization: Bearer abc123def456ghi789\nX-Forwarded-For: 98.86.4.131, 10.0.0.1\nSession::new(config)\n"),
            "Cookie: [secret]\n> Authorization: [secret]\nX-Forwarded-For: [ip-1], 10.0.0.1\nSession::new(config)\n"
        );
        assert_eq!(s.summary().as_deref(), Some("1 IP address, 2 secrets"));
        let already = r#"{"password": "[REDACTED]", "client_ip": "[ip-3]"} Cookie: [secret]"#;
        assert_eq!(scrub(already), already);
        // Indented, only HTTP header names count: the rest is code or YAML.
        let code = "    session_id: None,\n    authorization: String,\n    GH_TOKEN: ${{ github.token }}\n";
        assert_eq!(scrub(code), code);
        assert_eq!(scrub("  Cookie: a=b\n"), "  Cookie: [secret]\n");
        // A lone word other than the two headers is a prose label.
        let prose = "Login: the login endpoint returns 500\nToken: expired\n";
        assert_eq!(scrub(prose), prose);
        assert_eq!(
            scrub("DB_PASSWORD: hunter2\nUser-Agent: curl/8.4.0\n"),
            "DB_PASSWORD: [secret]\nUser-Agent: [user-agent-1]\n"
        );
        // The OTLP headers variable puts a space inside the value.
        assert_eq!(
            scrub("OTEL_EXPORTER_OTLP_HEADERS=Authorization=Bearer from-the-environment,x=1"),
            "OTEL_EXPORTER_OTLP_HEADERS=Authorization=[secret],x=1"
        );
    }

    #[test]
    fn emails_anywhere() {
        assert_eq!(
            scrub("from <Alice.Smith+tag@mail.example.co.uk>, alice.smith+tag@mail.example.co.uk"),
            "from <[email-1]>, [email-1]"
        );
        let kept = "git@github.com:org/repo.git and logo@2x.png and pkg@v1.2.3";
        assert_eq!(scrub(kept), kept);
    }

    #[test]
    fn ipv4_versions_and_longer_runs_are_not_addresses() {
        let kept = "v1.2.3.4 V8.8.8.8 1.2.3.4.5 8.8.8.8.in-addr Chrome/116.0.1938.76 010.1.2.3";
        assert_eq!(scrub(kept), kept);
        assert_eq!(scrub("release 52.20.30.40."), "release [ip-1].");
    }

    #[test]
    fn ipv6_addresses() {
        assert_eq!(
            scrub(
                "from 2600:1f18:24e6:b900::5 and [2a02:6b8::11]:443, net 2001:db8::/32, local ::1 fe80::1%eth0 fd12:3456::7"
            ),
            "from [ip-1] and [ip-2]:443, net [ip-3]/32, local ::1 fe80::1%eth0 fd12:3456::7"
        );
        let kept =
            "at 17:01:08 and 12:30, std::net::Ipv6Addr, dead::beef, a:b:c, 00:1a:2b:3c:4d:5e";
        assert_eq!(scrub(kept), kept);
        // An IPv4 address written as IPv6 is the IPv4 address.
        assert_eq!(
            scrub(r#"98.86.4.131 {"client_ip": "::ffff:98.86.4.131"}"#),
            r#"[ip-1] {"client_ip": "[ip-1]"}"#
        );
    }

    #[test]
    fn user_agents_in_plain_text() {
        assert_eq!(
            scrub(
                "| Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 | 12 |\nagent='Mozilla/5.0 (X11; Linux x86_64) Firefox/120.0' status=200\nseen Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)"
            ),
            "| [user-agent-1] | 12 |\nagent='[user-agent-2]' status=200\nseen [user-agent-3]"
        );
    }

    #[test]
    fn card_numbers() {
        assert_eq!(
            scrub(
                "cards 4111 1111 1111 1111, 5555-5555-5555-4444, 378282246310005 and 4111 1111 1111 1111 2026"
            ),
            "cards [card], [card], [card] and [card] 2026"
        );
        let kept = "bad 4111 1111 1111 1112, dates 2026-12-07 2026-12-08, ns 1765209606785938000, \
                    phone +4915112345678 555-123-4567, ratio 0.4111111111111111";
        assert_eq!(scrub(kept), kept);
    }

    #[test]
    fn query_values() {
        assert_eq!(
            scrub(
                "see https://example.com/search?q=alice&page=2#top and [cart](https://shop.example.org/cart?id=99&ref=)"
            ),
            "see https://example.com/search?q=[redacted]&page=[redacted]#top and [cart](https://shop.example.org/cart?id=[redacted]&ref=)"
        );
        assert_eq!(
            scrub("GET /api/users?name=alice&page=2 HTTP/1.1"),
            "GET /api/users?name=[redacted]&page=[redacted] HTTP/1.1"
        );
        // The key rule runs first and knows the value is an email.
        assert_eq!(
            scrub("https://example.com/?email=bob@example.com&page=2"),
            "https://example.com/?email=[email-1]&page=[redacted]"
        );
        let kept = "https://api.github.com/repos/o/r/issues?state=open https://GitHub.com/o/r/pulls?q=is%3Aopen";
        assert_eq!(scrub(kept), kept);
        assert_eq!(
            scrub("https://notgithub.com/x?q=1"),
            "https://notgithub.com/x?q=[redacted]"
        );
        // Secrets in a kept host's query are still hidden.
        assert_eq!(
            scrub("https://github.com/login?access_token=abc"),
            "https://github.com/login?access_token=[secret]"
        );
    }

    #[test]
    fn summary_wording() {
        let mut s = with(RedactConfig {
            extra_patterns: vec![r"ORD-\d{6}".into()],
            ..Default::default()
        });
        assert_eq!(s.summary(), None);
        s.scrub("from 98.86.4.131 and 35.161.72.27, mail alice@example.com, ua \"Mozilla/5.0 (X11) Firefox/120.0\", user_id=42, password=hunter2, card 4111 1111 1111 1111, order ORD-123456, https://example.com/a?q=x");
        assert_eq!(
            s.summary().as_deref(),
            Some(
                "2 IP addresses, 1 email address, 1 user agent, 1 user identifier, 1 secret, 1 card number, 1 query value, 1 other value"
            )
        );
        assert_eq!(s.total(), 9);
        s.scrub("mail bob@example.com, ua \"Mozilla/5.0 (Mac) Safari\", user_id=43, password=x, card 5555555555554444, order ORD-654321, https://example.com/a?q=y");
        assert_eq!(
            s.summary().as_deref(),
            Some(
                "2 IP addresses, 2 email addresses, 2 user agents, 2 user identifiers, 2 secrets, 2 card numbers, 2 query values, 2 other values"
            )
        );
    }

    #[test]
    fn config_reads_from_yaml() {
        let cfg: RedactConfig = serde_yaml_ng::from_str(
            "private_ips: true\nextra_keys: [channelName]\nallow: [\"203.0.113.7\"]\n",
        )
        .unwrap();
        assert!(cfg.private_ips);
        assert_eq!(cfg.extra_keys, ["channelName"]);
        assert!(cfg.extra_patterns.is_empty());
        assert_eq!(cfg.allow, ["203.0.113.7"]);
        assert!(serde_yaml_ng::from_str::<RedactConfig>("private_ip: true\n").is_err());
        let empty: RedactConfig = serde_yaml_ng::from_str("{}").unwrap();
        assert!(!empty.private_ips);
    }
}
