//! Strict startup configuration for cpervisor.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str;
use std::sync::Arc;

pub const DEFAULT_CONFIG_FILE: &str = "cpervisor.toml";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProfileName(String);

impl ProfileName {
    pub fn new(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err("profile name must not be empty".to_string());
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedProfile {
    pub name: ProfileName,
    pub endpoint: String,
    pub model: String,
}

#[derive(Clone, Debug)]
pub struct StartupConfig {
    pub cockpit: bool,
    pub instructions: Arc<str>,
    pub web_enabled: bool,
    pub web_search_providers: Vec<String>,
    pub profile: ResolvedProfile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub code: &'static str,
    pub message: String,
}

impl ConfigError {
    fn new(code: &'static str, message: impl std::fmt::Display) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
}

#[derive(Default)]
struct ParsedProfile {
    endpoint: Option<String>,
    model: Option<String>,
}

struct ParsedConfig {
    cockpit: bool,
    instructions_file: String,
    web_enabled: bool,
    web_search_providers: Vec<String>,
    profiles: BTreeMap<String, ParsedProfile>,
}

pub fn load_startup_config(
    invocation_cwd: &Path,
    selected_config: Option<&Path>,
    selected_profile: ProfileName,
) -> Result<StartupConfig, ConfigError> {
    let config_path = match selected_config {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => invocation_cwd.join(path),
        None => invocation_cwd.join(DEFAULT_CONFIG_FILE),
    };

    let config_bytes = fs::read(&config_path).map_err(|error| {
        ConfigError::new(
            "CONFIG_FAILED",
            format!("cannot read {}: {error}", config_path.display()),
        )
    })?;
    let config_text = str::from_utf8(&config_bytes).map_err(|error| {
        ConfigError::new(
            "CONFIG_FAILED",
            format!("{} is not valid UTF-8: {error}", config_path.display()),
        )
    })?;
    let parsed = parse_config(config_text).map_err(|message| {
        ConfigError::new(
            "CONFIG_FAILED",
            format!("invalid {}: {message}", config_path.display()),
        )
    })?;
    let profile = resolve_profile(&parsed, selected_profile)
        .map_err(|message| ConfigError::new("CONFIG_FAILED", message))?;

    let configured_path = PathBuf::from(parsed.instructions_file);
    let instructions_path = if configured_path.is_absolute() {
        configured_path
    } else {
        config_path
            .parent()
            .unwrap_or(Path::new("."))
            .join(configured_path)
    };

    let instructions_bytes = fs::read(&instructions_path).map_err(|error| {
        ConfigError::new(
            "INSTRUCTIONS_FAILED",
            format!("cannot read {}: {error}", instructions_path.display()),
        )
    })?;
    let instructions_text = str::from_utf8(&instructions_bytes).map_err(|error| {
        ConfigError::new(
            "INSTRUCTIONS_FAILED",
            format!(
                "{} is not valid UTF-8: {error}",
                instructions_path.display()
            ),
        )
    })?;
    if instructions_text.trim().is_empty() {
        return Err(ConfigError::new(
            "INSTRUCTIONS_FAILED",
            format!("{} contains only whitespace", instructions_path.display()),
        ));
    }

    Ok(StartupConfig {
        cockpit: parsed.cockpit,
        instructions: Arc::<str>::from(instructions_text),
        web_enabled: parsed.web_enabled,
        web_search_providers: parsed.web_search_providers,
        profile,
    })
}

fn resolve_profile(
    parsed: &ParsedConfig,
    selected: ProfileName,
) -> Result<ResolvedProfile, String> {
    let selected_name = selected.as_str().to_string();
    let profile = parsed
        .profiles
        .get(&selected_name)
        .ok_or_else(|| format!("profile {selected_name:?} not found in cpervisor.toml"))?;

    let required_string = |value: &Option<String>, key: &str| -> Result<String, String> {
        value
            .as_ref()
            .filter(|value| !value.trim().is_empty())
            .cloned()
            .ok_or_else(|| format!("profile {selected_name:?}: missing required {key}"))
    };

    Ok(ResolvedProfile {
        name: selected,
        endpoint: required_string(&profile.endpoint, "endpoint")?,
        model: required_string(&profile.model, "model")?,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Table {
    Ui,
    Agent,
    Web,
    WebSearch,
    Profile(String),
}

fn parse_config(text: &str) -> Result<ParsedConfig, String> {
    // Optional configuration may be absent where explicitly allowed, but configuration that is present is parsed strictly so typos or duplicate values cannot silently alter runtime behavior.
    let mut current: Option<Table> = None;
    let mut cockpit = None;
    let mut saw_ui = false;
    let mut saw_agent = false;
    let mut saw_web = false;
    let mut saw_web_search = false;
    let mut instructions_file: Option<String> = None;
    let mut web_enabled: Option<bool> = None;
    let mut providers: Option<Vec<String>> = None;
    let mut profiles: BTreeMap<String, ParsedProfile> = BTreeMap::new();

    for (index, original_line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(original_line)
            .map_err(|error| format!("line {line_number}: {error}"))?
            .trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') {
            let table = match line {
                "[ui]" => {
                    if saw_ui {
                        return Err(format!("line {line_number}: duplicate [ui] table"));
                    }
                    saw_ui = true;
                    Table::Ui
                }
                "[agent]" => {
                    if saw_agent {
                        return Err(format!("line {line_number}: duplicate [agent] table"));
                    }
                    saw_agent = true;
                    Table::Agent
                }
                "[web]" => {
                    if saw_web {
                        return Err(format!("line {line_number}: duplicate [web] table"));
                    }
                    saw_web = true;
                    Table::Web
                }
                "[web.search]" => {
                    if saw_web_search {
                        return Err(format!("line {line_number}: duplicate [web.search] table"));
                    }
                    saw_web_search = true;
                    Table::WebSearch
                }
                _ if line.starts_with("[profiles.") && line.ends_with(']') => {
                    let name = &line["[profiles.".len()..line.len() - 1];
                    if name.trim().is_empty() {
                        return Err(format!(
                            "line {line_number}: profile name must not be empty"
                        ));
                    }
                    if profiles.contains_key(name) {
                        return Err(format!(
                            "line {line_number}: duplicate [profiles.{name}] table"
                        ));
                    }
                    profiles.insert(name.to_string(), ParsedProfile::default());
                    Table::Profile(name.to_string())
                }
                _ => {
                    return Err(format!(
                        "line {line_number}: unknown or malformed table {line:?}"
                    ))
                }
            };
            current = Some(table);
            continue;
        }

        let (key, raw_value) = line
            .split_once('=')
            .ok_or_else(|| format!("line {line_number}: expected key = value"))?;
        let key = key.trim();
        let raw_value = raw_value.trim();
        match current.as_ref() {
            Some(Table::Ui) => {
                if key != "cockpit" {
                    return Err(format!("line {line_number}: unknown key in [ui]: {key}"));
                }
                if cockpit.is_some() {
                    return Err(format!("line {line_number}: duplicate ui.cockpit setting"));
                }
                cockpit = Some(parse_toml_bool(raw_value).map_err(|e| format!("line {line_number}: {e}"))?);
            }
            Some(Table::Agent) => {
                if key != "instructions_file" {
                    return Err(format!("line {line_number}: unknown key in [agent]: {key}"));
                }
                if instructions_file.is_some() {
                    return Err(format!(
                        "line {line_number}: duplicate instructions_file setting"
                    ));
                }
                let value = parse_basic_toml_string(raw_value)
                    .map_err(|error| format!("line {line_number}: {error}"))?;
                if value.trim().is_empty() {
                    return Err(format!(
                        "line {line_number}: instructions_file must not be empty"
                    ));
                }
                instructions_file = Some(value);
            }
            Some(Table::Web) => {
                if key != "enabled" {
                    return Err(format!("line {line_number}: unknown key in [web]: {key}"));
                }
                if web_enabled.is_some() {
                    return Err(format!("line {line_number}: duplicate web.enabled setting"));
                }
                web_enabled = Some(
                    parse_toml_bool(raw_value)
                        .map_err(|error| format!("line {line_number}: {error}"))?,
                );
            }
            Some(Table::WebSearch) => {
                if key != "providers" {
                    return Err(format!(
                        "line {line_number}: unknown key in [web.search]: {key}"
                    ));
                }
                if providers.is_some() {
                    return Err(format!(
                        "line {line_number}: duplicate web.search.providers setting"
                    ));
                }
                providers = Some(
                    parse_basic_toml_string_array(raw_value)
                        .map_err(|error| format!("line {line_number}: {error}"))?,
                );
            }
            Some(Table::Profile(name)) => {
                let profile = profiles
                    .get_mut(name)
                    .expect("profile table initialized before profile keys are parsed");
                match key {
                    "endpoint" => {
                        if profile.endpoint.is_some() {
                            return Err(format!(
                                "line {line_number}: duplicate endpoint setting in [profiles.{}]",
                                name
                            ));
                        }
                        let value = parse_basic_toml_string(raw_value)
                            .map_err(|error| format!("line {line_number}: {error}"))?;
                        if value.trim().is_empty() {
                            return Err(format!("line {line_number}: endpoint must not be empty"));
                        }
                        profile.endpoint = Some(value);
                    }
                    "model" => {
                        if profile.model.is_some() {
                            return Err(format!(
                                "line {line_number}: duplicate model setting in [profiles.{}]",
                                name
                            ));
                        }
                        let value = parse_basic_toml_string(raw_value)
                            .map_err(|error| format!("line {line_number}: {error}"))?;
                        if value.trim().is_empty() {
                            return Err(format!("line {line_number}: model must not be empty"));
                        }
                        profile.model = Some(value);
                    }
                    _ => {
                        return Err(format!(
                            "line {line_number}: unknown key in [profiles.{}]: {key}",
                            name
                        ))
                    }
                }
            }
            None => {
                return Err(format!("line {line_number}: unknown top-level key {key:?}"));
            }
        }
    }

    if !saw_agent {
        return Err("missing [agent] table".to_string());
    }
    let instructions_file = instructions_file
        .ok_or_else(|| "missing instructions_file setting in [agent]".to_string())?;
    let providers = providers.unwrap_or_else(|| {
        vec![
            "brave".to_string(),
            "bing".to_string(),
            "google".to_string(),
        ]
    });
    if providers.is_empty() {
        return Err("web.search.providers must contain at least one provider".to_string());
    }
    let mut seen = std::collections::BTreeSet::new();
    for provider in &providers {
        if !matches!(provider.as_str(), "brave" | "bing" | "google") {
            return Err(format!(
                "unsupported web.search provider {provider:?}; supported values are \"brave\", \"bing\", and \"google\""
            ));
        }
        if !seen.insert(provider.clone()) {
            return Err(format!("duplicate web.search provider {provider:?}"));
        }
    }

    Ok(ParsedConfig {
        cockpit: cockpit.unwrap_or(false),
        instructions_file,
        web_enabled: web_enabled.unwrap_or(true),
        web_search_providers: providers,
        profiles,
    })
}

fn parse_toml_bool(raw: &str) -> Result<bool, &'static str> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err("web.enabled must be true or false"),
    }
}

fn parse_basic_toml_string(raw: &str) -> Result<String, String> {
    if !raw.starts_with('"') {
        return Err("value must be a TOML basic string".to_string());
    }

    let mut out = String::new();
    let mut chars = raw[1..].chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                if chars.next().is_some() {
                    return Err("unexpected characters after string".to_string());
                }
                return Ok(out);
            }
            '\\' => {
                let escape = chars
                    .next()
                    .ok_or_else(|| "unterminated escape in string".to_string())?;
                match escape {
                    'b' => out.push('\u{0008}'),
                    't' => out.push('\t'),
                    'n' => out.push('\n'),
                    'f' => out.push('\u{000c}'),
                    'r' => out.push('\r'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'u' => out.push(parse_unicode_escape(&mut chars, 4)?),
                    'U' => out.push(parse_unicode_escape(&mut chars, 8)?),
                    _ => return Err(format!("invalid TOML escape: \\{escape}")),
                }
            }
            ch if is_forbidden_toml_control(ch) => {
                return Err("unescaped control character in string".to_string());
            }
            _ => out.push(ch),
        }
    }

    Err("unterminated string".to_string())
}

fn parse_basic_toml_string_array(raw: &str) -> Result<Vec<String>, String> {
    let raw = raw.trim();
    if !raw.starts_with('[') || !raw.ends_with(']') {
        return Err("value must be a TOML array of basic strings".to_string());
    }
    let inner = raw[1..raw.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }

    let mut values = Vec::new();
    let mut start = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in inner.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            ',' => {
                let item = inner[start..index].trim();
                if item.is_empty() {
                    return Err("empty item in TOML string array".to_string());
                }
                values.push(parse_basic_toml_string(item)?);
                start = index + 1;
            }
            _ => {}
        }
    }
    if in_string || escaped {
        return Err("unterminated quoted string in TOML array".to_string());
    }
    let item = inner[start..].trim();
    if item.is_empty() {
        return Err("trailing comma is not supported in this configuration array".to_string());
    }
    values.push(parse_basic_toml_string(item)?);
    Ok(values)
}

fn parse_unicode_escape(
    chars: &mut impl Iterator<Item = char>,
    digits: usize,
) -> Result<char, String> {
    let mut value = 0_u32;
    for _ in 0..digits {
        let ch = chars
            .next()
            .ok_or_else(|| "truncated Unicode escape".to_string())?;
        let digit = ch
            .to_digit(16)
            .ok_or_else(|| "non-hex digit in Unicode escape".to_string())?;
        value = value * 16 + digit;
    }

    let ch = char::from_u32(value).ok_or_else(|| "invalid Unicode scalar".to_string())?;
    if is_forbidden_toml_control(ch) {
        return Err("forbidden control character in string".to_string());
    }
    Ok(ch)
}

fn is_forbidden_toml_control(ch: char) -> bool {
    matches!(ch as u32, 0x00..=0x08 | 0x0a..=0x1f | 0x7f)
}

fn strip_comment(line: &str) -> Result<&str, &'static str> {
    let mut in_string = false;
    let mut escaped = false;

    for (index, ch) in line.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '#' => return Ok(&line[..index]),
            _ => {}
        }
    }

    if in_string || escaped {
        Err("unterminated quoted string")
    } else {
        Ok(line)
    }
}
