//! Command templates: `{{secret:<name>}}` and `{{param}}` placeholders.
//!
//! A saved command may name values that only exist at run time. Two kinds are supported, and
//! nothing else is special:
//!
//! - `{{param}}`, `{{param:default}}` and `{{param:one|two|three}}` are filled from the values the
//!   person supplies in the Run dialog. A parameter with options defaults to its first option, so a
//!   picker always has a valid value.
//! - `{{secret:<name>}}` is read from the unlocked vault by name, case-insensitively, at the moment
//!   the command is built. The value is never stored, copied into a draft, or written to disk.
//!
//! Everything else is literal text. A `{{` that does not close, an empty or malformed placeholder,
//! and a reference that does not name a parameter or a secret are all kept exactly as typed rather
//! than guessed at or dropped. `\{{` and `\}}` write the braces literally, which is the way to put a
//! placeholder's syntax into a command without it being resolved.
//!
//! Parsing is separate from resolution on purpose: a screen can list a command's parameters and
//! secret references without the vault being open, and it never receives a secret value from it. The
//! resolved command is built in [`Template::render`], and [`Rendered::redact`] is the only thing
//! that may turn a captured stream back into something a window is allowed to show.

use std::collections::BTreeMap;
use std::fmt;

/// What a resolved secret value is replaced with in captured output.
pub const REDACTED: &str = "[REDACTED]";

/// One piece of a parsed command: literal text or a placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Text(String),
    Parameter(Parameter),
    Secret(SecretRef),
}

/// `{{name}}`, `{{name:default}}` or `{{name:one|two}}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameter {
    pub name: String,
    /// The fallback when no value is supplied. Never combined with `options`.
    pub default: Option<String>,
    /// The choices offered for this parameter, in the order they were written. Empty when the
    /// parameter is free text.
    pub options: Vec<String>,
}

impl Parameter {
    /// The value the Run dialog opens with: the default, else the first option.
    pub fn prefill(&self) -> Option<String> {
        self.default
            .clone()
            .or_else(|| self.options.first().cloned())
    }

    /// The value to substitute, given what the person supplied.
    fn value(&self, supplied: Option<&String>) -> Result<String, TemplateError> {
        let value = supplied
            .filter(|value| !value.trim().is_empty())
            .cloned()
            .or_else(|| self.prefill())
            .ok_or_else(|| TemplateError::MissingParameter {
                name: self.name.clone(),
            })?;
        if !self.options.is_empty() && !self.options.iter().any(|option| option == &value) {
            return Err(TemplateError::InvalidOption {
                name: self.name.clone(),
                value,
                options: self.options.clone(),
            });
        }
        Ok(value)
    }
}

/// `{{secret:<name>}}`. The name is kept as written; lookup is case-insensitive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    pub name: String,
}

/// A parsed command. Cloning it clones only the template text, never a secret.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Template {
    parts: Vec<Part>,
}

impl Template {
    pub fn parse(source: &str) -> Template {
        let mut parts: Vec<Part> = Vec::new();
        let mut text = String::new();
        let mut rest = source;
        while let Some(ch) = rest.chars().next() {
            if ch == '\\' {
                let mut chars = rest.chars();
                chars.next();
                match chars.next() {
                    Some(escaped @ ('{' | '}')) => {
                        text.push(escaped);
                        rest = chars.as_str();
                    }
                    _ => {
                        text.push(ch);
                        rest = &rest[1..];
                    }
                }
                continue;
            }
            if ch == '{' && rest.starts_with("{{") {
                if let Some((part, tail)) = placeholder(rest) {
                    if !text.is_empty() {
                        parts.push(Part::Text(std::mem::take(&mut text)));
                    }
                    parts.push(part);
                    rest = tail;
                    continue;
                }
            }
            text.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
        if !text.is_empty() {
            parts.push(Part::Text(text));
        }
        Template { parts }
    }

    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// True for a command with no placeholders, so the ordinary path can skip resolution entirely.
    pub fn is_literal(&self) -> bool {
        self.parts.iter().all(|part| matches!(part, Part::Text(_)))
    }

    /// Every distinct parameter, in the order it first appears. A repeated name keeps its first
    /// written form: `{{env:a}} {{env:b}}` is one input, not two.
    pub fn parameters(&self) -> Vec<Parameter> {
        let mut found: Vec<Parameter> = Vec::new();
        for part in &self.parts {
            if let Part::Parameter(parameter) = part {
                if !found.iter().any(|seen| seen.name == parameter.name) {
                    found.push(parameter.clone());
                }
            }
        }
        found
    }

    /// Every distinct secret reference, in the order it first appears. Names are compared
    /// case-insensitively, because that is how the vault resolves them.
    pub fn secrets(&self) -> Vec<SecretRef> {
        let mut found: Vec<SecretRef> = Vec::new();
        for part in &self.parts {
            if let Part::Secret(secret) = part {
                if !found
                    .iter()
                    .any(|seen| seen.name.eq_ignore_ascii_case(&secret.name))
                {
                    found.push(secret.clone());
                }
            }
        }
        found
    }

    /// Builds the command, reading every secret through `lookup`.
    ///
    /// The returned [`Rendered`] carries the resolved command and the secret values that must be
    /// redacted from anything the command prints. It deliberately has no `Debug` that shows them.
    pub fn render(
        &self,
        values: &BTreeMap<String, String>,
        mut lookup: impl FnMut(&str) -> SecretLookup,
    ) -> Result<Rendered, TemplateError> {
        let mut command = String::new();
        let mut secrets: Vec<String> = Vec::new();
        let mut bindings = Vec::new();
        let mut quote = None;
        for part in &self.parts {
            let value = match part {
                Part::Text(text) => {
                    command.push_str(text);
                    // Keep the expansion in double quotes even in templates such as
                    // 'Bearer {{secret:token}}'. Never splice a value into shell source.
                    let mut chars = text.chars();
                    while let Some(ch) = chars.next() {
                        match (quote, ch) {
                            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
                            (Some('\''), _) => {}
                            (_, '\\') => {
                                chars.next();
                            }
                            (None, '\'' | '"') => quote = Some(ch),
                            _ => {}
                        }
                    }
                    continue;
                }
                Part::Parameter(parameter) => parameter.value(values.get(&parameter.name))?,
                Part::Secret(secret) => match lookup(&secret.name) {
                    SecretLookup::Found(value) => {
                        if !value.is_empty() {
                            secrets.push(value.clone());
                        }
                        value
                    }
                    SecretLookup::Locked => {
                        return Err(TemplateError::VaultLocked {
                            name: secret.name.clone(),
                        })
                    }
                    SecretLookup::Missing => {
                        return Err(TemplateError::MissingSecret {
                            name: secret.name.clone(),
                        })
                    }
                    SecretLookup::Ambiguous => {
                        return Err(TemplateError::AmbiguousSecret {
                            name: secret.name.clone(),
                        })
                    }
                },
            };
            let key = format!("DEV_CONSOLE_ARG_{}", bindings.len());
            let delimiter = match quote {
                Some('"') => "",
                Some('\'') => "'\"",
                _ => "\"",
            };
            command.push_str(delimiter);
            command.push_str(&format!("${{{key}}}"));
            command.extend(delimiter.chars().rev());
            bindings.push((key, value));
        }
        Ok(Rendered {
            command,
            secrets,
            bindings,
        })
    }
}

/// One placeholder at the start of `source`, or `None` when it is not one and must stay literal.
fn placeholder(source: &str) -> Option<(Part, &str)> {
    let close = source[2..].find("}}")?;
    let inner = &source[2..2 + close];
    let tail = &source[2 + close + 2..];
    // A brace inside means this was not a placeholder at all: leave it to be re-parsed as text.
    if inner.contains('{') || inner.contains('}') {
        return None;
    }
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (head, spec) = match trimmed.split_once(':') {
        Some((head, spec)) => (head.trim(), Some(spec)),
        None => (trimmed, None),
    };
    let part = if head.eq_ignore_ascii_case("secret") {
        let name = spec?.trim();
        if name.is_empty() {
            return None;
        }
        Part::Secret(SecretRef {
            name: name.to_owned(),
        })
    } else {
        if head.is_empty() || !head.chars().all(is_parameter_char) {
            return None;
        }
        let mut default = None;
        let mut options = Vec::new();
        if let Some(spec) = spec {
            let spec = spec.trim();
            if spec.is_empty() {
                return None;
            }
            if spec.contains('|') {
                for option in spec.split('|') {
                    let option = option.trim();
                    if option.is_empty() {
                        return None;
                    }
                    options.push(option.to_owned());
                }
            } else {
                default = Some(spec.to_owned());
            }
        }
        Part::Parameter(Parameter {
            name: head.to_owned(),
            default,
            options,
        })
    };
    Some((part, tail))
}

fn is_parameter_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.')
}

/// What the vault knows about one `{{secret:<name>}}` reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretLookup {
    Found(String),
    Locked,
    Missing,
    Ambiguous,
}

/// A command with its parameter and secret placeholders filled in.
///
/// `Debug` reports only that values were resolved: a derived one would put them in a log line.
#[derive(Clone)]
pub struct Rendered {
    command: String,
    secrets: Vec<String>,
    pub(crate) bindings: Vec<(String, String)>,
}

impl Rendered {
    pub fn command(&self) -> &str {
        &self.command
    }

    /// How many non-empty secret values this command was built from.
    pub fn secret_count(&self) -> usize {
        self.secrets.len()
    }

    /// Replaces every resolved secret value with [`REDACTED`]. Longer values are replaced first so
    /// one secret that contains another cannot leave a fragment behind.
    pub fn redact(&self, text: &str) -> String {
        let mut terms: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
        if terms.is_empty() {
            return text.to_owned();
        }
        terms.sort_by_key(|term| std::cmp::Reverse(term.len()));
        let mut out = text.to_owned();
        for term in terms {
            out = out.replace(term, REDACTED);
        }
        out
    }

    /// Redacts a captured pair of streams in place.
    pub fn redact_output(&self, stdout: &mut String, stderr: &mut String) {
        if self.secrets.is_empty() {
            return;
        }
        *stdout = self.redact(stdout);
        *stderr = self.redact(stderr);
    }
}

impl fmt::Debug for Rendered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rendered")
            .field("command", &"[resolved command]")
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

/// Why a template could not be resolved. Messages name the placeholder, never a secret value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateError {
    MissingParameter {
        name: String,
    },
    InvalidOption {
        name: String,
        value: String,
        options: Vec<String>,
    },
    MissingSecret {
        name: String,
    },
    AmbiguousSecret {
        name: String,
    },
    VaultLocked {
        name: String,
    },
}

impl TemplateError {
    /// The vault's own `Locked` error where that is what happened, so a caller can react to a
    /// locked vault without parsing a sentence.
    pub fn is_locked(&self) -> bool {
        matches!(self, TemplateError::VaultLocked { .. })
    }
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TemplateError::MissingParameter { name } => {
                write!(f, "the parameter “{name}” needs a value")
            }
            TemplateError::InvalidOption {
                name,
                value,
                options,
            } => write!(
                f,
                "“{value}” is not one of the options for “{name}” ({})",
                options.join(", ")
            ),
            TemplateError::MissingSecret { name } => {
                write!(f, "no secret named “{name}” was found")
            }
            TemplateError::AmbiguousSecret { name } => write!(
                f,
                "more than one secret is named “{name}”; rename one so it is unambiguous"
            ),
            TemplateError::VaultLocked { name } => write!(
                f,
                "the vault is locked, so the secret “{name}” cannot be read"
            ),
        }
    }
}

impl std::error::Error for TemplateError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn a_plain_command_is_one_literal_part_and_renders_unchanged() {
        let template = Template::parse("cargo test --workspace");
        assert!(template.is_literal());
        assert!(template.parameters().is_empty());
        assert!(template.secrets().is_empty());
        let rendered = template
            .render(&BTreeMap::new(), |_| SecretLookup::Missing)
            .expect("literal command");
        assert_eq!(rendered.command(), "cargo test --workspace");
        assert_eq!(rendered.secret_count(), 0);
        assert!(
            Template::parse("").is_literal(),
            "an empty command has nothing to resolve"
        );
    }

    #[test]
    fn parameters_carry_defaults_and_enumerated_options() {
        let template = Template::parse(
            "deploy {{target:staging|production}} to {{host:example.test}} {{note}}",
        );
        let parameters = template.parameters();
        assert_eq!(parameters.len(), 3);
        assert_eq!(parameters[0].name, "target");
        assert_eq!(parameters[0].options, ["staging", "production"]);
        assert_eq!(parameters[0].default, None);
        assert_eq!(parameters[0].prefill().as_deref(), Some("staging"));
        assert_eq!(parameters[1].name, "host");
        assert_eq!(parameters[1].default.as_deref(), Some("example.test"));
        assert_eq!(parameters[1].prefill().as_deref(), Some("example.test"));
        assert_eq!(parameters[2].name, "note");
        assert_eq!(parameters[2].prefill(), None);
    }

    #[test]
    fn supplied_values_override_defaults_and_options_are_validated() {
        let template = Template::parse("{{env}} {{region:eu|us}}");
        let rendered = template
            .render(&values(&[("env", "staging"), ("region", "us")]), |_| {
                SecretLookup::Missing
            })
            .expect("render");
        assert_eq!(rendered.bindings[0].1, "staging");
        assert_eq!(rendered.bindings[1].1, "us");
        // A supplied value wins over the prefill.
        let rendered = template
            .render(&values(&[("env", "prod")]), |_| SecretLookup::Missing)
            .expect("render");
        assert_eq!(rendered.bindings[0].1, "prod");
        assert_eq!(rendered.bindings[1].1, "eu");
        let error = template
            .render(&values(&[("env", "prod"), ("region", "moon")]), |_| {
                SecretLookup::Missing
            })
            .expect_err("moon is not a choice");
        assert_eq!(
            error.to_string(),
            "“moon” is not one of the options for “region” (eu, us)"
        );
    }

    #[test]
    fn a_parameter_without_a_value_or_default_is_an_error() {
        let template = Template::parse("echo {{missing}}");
        let error = template
            .render(&BTreeMap::new(), |_| SecretLookup::Missing)
            .expect_err("nothing to substitute");
        assert_eq!(error.to_string(), "the parameter “missing” needs a value");
        assert!(!error.is_locked());
        // An empty string counts as no value, so the default is used rather than an empty word.
        let template = Template::parse("echo {{name:fallback}}");
        let rendered = template
            .render(&values(&[("name", "   ")]), |_| SecretLookup::Missing)
            .expect("render");
        assert_eq!(rendered.bindings[0].1, "fallback");
    }

    #[test]
    fn escaped_and_malformed_braces_are_kept_literally_without_panicking() {
        for (source, expected) in [
            (r"echo \{{param}}", "echo {{param}}"),
            (r"echo \}}", "echo }}"),
            ("echo {{param", "echo {{param"),
            ("echo {{}}", "echo {{}}"),
            ("echo {{ }}", "echo {{ }}"),
            ("echo {{:x}}", "echo {{:x}}"),
            ("echo {{param:}}", "echo {{param:}}"),
            ("echo {{param:a|}}", "echo {{param:a|}}"),
            ("echo {{param:|b}}", "echo {{param:|b}}"),
            ("echo {{secret:}}", "echo {{secret:}}"),
            ("echo {{secret}}", "echo {{secret}}"),
            ("echo {{bad name}}", "echo {{bad name}}"),
            ("echo {{a {{b", "echo {{a {{b"),
            ("echo { single }", "echo { single }"),
            (
                "echo 日本語 {{city:東京}}",
                r#"echo 日本語 "${DEV_CONSOLE_ARG_0}""#,
            ),
        ] {
            let template = Template::parse(source);
            let rendered = template
                .render(&values(&[("city", "東京")]), |_| SecretLookup::Missing)
                .expect("render");
            assert_eq!(
                rendered.command(),
                expected,
                "parsing {source} must not lose text"
            );
        }
        // The escaped pair survives a second parse too: it is text, not placeholder syntax.
        let template = Template::parse(r"\{{secret:token}}");
        assert!(template.is_literal());
        assert!(template.secrets().is_empty());
    }

    #[test]
    fn each_parameter_and_secret_is_listed_once() {
        let template =
            Template::parse("{{env}} {{env:a}} {{secret:Token}} {{secret:token}} {{other}}");
        let parameters: Vec<_> = template
            .parameters()
            .into_iter()
            .map(|parameter| parameter.name)
            .collect();
        assert_eq!(parameters, ["env", "other"]);
        let secrets: Vec<_> = template
            .secrets()
            .into_iter()
            .map(|secret| secret.name)
            .collect();
        assert_eq!(secrets, ["Token"]);
    }

    #[test]
    fn a_secret_is_read_through_the_lookup_and_redacted_from_output() {
        let template = Template::parse("echo '{{secret:Registry Token}}' && false");
        let mut asked = String::new();
        let rendered = template
            .render(&BTreeMap::new(), |name| {
                asked = name.to_owned();
                SecretLookup::Found("synthetic-value-1".into())
            })
            .expect("render");
        assert_eq!(asked, "Registry Token");
        assert!(!rendered.command().contains("synthetic-value-1"));
        assert_eq!(rendered.secret_count(), 1);
        assert_eq!(
            rendered.redact("synthetic-value-1\nsynthetic-value-1\n"),
            "[REDACTED]\n[REDACTED]\n"
        );
        assert_eq!(rendered.redact("nothing to hide"), "nothing to hide");
        let mut stdout = "synthetic-value-1".to_owned();
        let mut stderr = "warning: synthetic-value-1".to_owned();
        rendered.redact_output(&mut stdout, &mut stderr);
        assert_eq!(stdout, "[REDACTED]");
        assert_eq!(stderr, "warning: [REDACTED]");
        // And the resolved value is not reachable through the type's own rendering.
        assert!(!format!("{rendered:?}").contains("synthetic-value-1"));
    }

    #[test]
    fn a_longer_secret_that_contains_a_shorter_one_is_redacted_whole() {
        let template = Template::parse("{{secret:a}} {{secret:b}}");
        let rendered = template
            .render(&BTreeMap::new(), |name| {
                SecretLookup::Found(if name == "a" { "token" } else { "token-extra" }.into())
            })
            .expect("render");
        assert_eq!(
            rendered.redact("token-extra and token"),
            "[REDACTED] and [REDACTED]"
        );
    }

    #[test]
    fn an_empty_secret_is_substituted_but_never_redacts_everything() {
        let template = Template::parse("echo {{secret:blank}}");
        let rendered = template
            .render(&BTreeMap::new(), |_| SecretLookup::Found(String::new()))
            .expect("render");
        assert!(rendered.bindings[0].1.is_empty());
        assert_eq!(rendered.secret_count(), 0);
        assert_eq!(rendered.redact("nothing"), "nothing");
    }

    #[test]
    fn locked_missing_and_ambiguous_secrets_are_distinct_clean_errors() {
        let template = Template::parse("echo {{secret:Registry Token}}");
        let locked = template
            .render(&BTreeMap::new(), |_| SecretLookup::Locked)
            .expect_err("locked");
        assert!(locked.is_locked());
        assert_eq!(
            locked.to_string(),
            "the vault is locked, so the secret “Registry Token” cannot be read"
        );
        let missing = template
            .render(&BTreeMap::new(), |_| SecretLookup::Missing)
            .expect_err("missing");
        assert_eq!(
            missing.to_string(),
            "no secret named “Registry Token” was found"
        );
        let ambiguous = template
            .render(&BTreeMap::new(), |_| SecretLookup::Ambiguous)
            .expect_err("ambiguous");
        assert_eq!(
            ambiguous.to_string(),
            "more than one secret is named “Registry Token”; rename one so it is unambiguous"
        );
        for error in [locked, missing, ambiguous] {
            assert!(
                !error.to_string().contains("synthetic-value"),
                "an error may name the placeholder but never a value"
            );
        }
    }
}
