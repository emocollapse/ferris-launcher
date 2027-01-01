use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

use regex::Regex;
use serde_json::Value;
use uuid::Uuid;

use crate::{
    FlmError, Result,
    config::{InstanceConfig, Settings},
    java::JavaInstallation,
    launch::LaunchRequest,
    mojang::{VersionDetails, VersionSummary},
    paths::DataPaths,
    vanilla::InstalledVersion,
};

#[derive(Debug, Clone)]
pub struct OfflineIdentity {
    pub username: String,
    pub uuid: Uuid,
}

#[derive(Debug, Clone)]
pub struct LaunchPlanner {
    paths: DataPaths,
    minimum_memory_mb: u32,
    maximum_memory_mb: u32,
}

impl LaunchPlanner {
    pub fn new(paths: DataPaths, settings: &Settings) -> Result<Self> {
        settings.validate()?;
        Ok(Self {
            paths,
            minimum_memory_mb: settings.minimum_memory_mb,
            maximum_memory_mb: settings.maximum_memory_mb,
        })
    }

    pub fn plan(
        &self,
        instance: &InstanceConfig,
        version: &VersionSummary,
        details: &VersionDetails,
        installed: &InstalledVersion,
        java: &JavaInstallation,
        identity: &OfflineIdentity,
    ) -> Result<LaunchRequest> {
        validate_username(&identity.username)?;
        if instance.game_version_id != version.id
            || instance.game_version_id != details.id
            || instance.game_version_id != installed.version_id
        {
            return Err(FlmError::Integrity {
                path: self.paths.versions.join(&instance.game_version_id),
                reason: "Profile, Mojang metadata and installed version IDs do not match".into(),
            });
        }
        let required_java = details
            .java_version
            .as_ref()
            .map_or(installed.java_major, |version| version.major_version);
        if java.major_version != required_java {
            return Err(FlmError::InvalidInput(format!(
                "Minecraft {} requires Java {}, but selected runtime is Java {}",
                instance.game_version_id, required_java, java.major_version
            )));
        }

        let profile_dir = self.paths.instances.join(instance.id.to_string());
        let game_dir = profile_dir.join("game");
        fs::create_dir_all(&game_dir).map_err(|error| FlmError::io(&game_dir, error))?;

        let mut classpath = installed.libraries.clone();
        classpath.push(installed.client_jar.clone());
        let mut seen_classpath = HashSet::new();
        classpath.retain(|path| seen_classpath.insert(path.clone()));
        for path in &classpath {
            if !path.is_file() {
                return Err(FlmError::Integrity {
                    path: path.clone(),
                    reason: "A required classpath artifact is missing".into(),
                });
            }
        }

        let mut values = HashMap::new();
        values.insert("auth_player_name".into(), identity.username.clone());
        values.insert("version_name".into(), instance.game_version_id.clone());
        values.insert("game_directory".into(), path_value(&game_dir));
        values.insert("assets_root".into(), path_value(&self.paths.assets));
        values.insert("assets_index_name".into(), installed.asset_index_id.clone());
        values.insert("auth_uuid".into(), identity.uuid.hyphenated().to_string());
        values.insert("auth_access_token".into(), "0".into());
        values.insert("user_type".into(), "legacy".into());
        values.insert("version_type".into(), version.version_type.clone());
        values.insert("natives_directory".into(), path_value(&installed.natives_directory));
        values.insert("launcher_name".into(), "Ferris Launcher".into());
        values.insert("launcher_version".into(), env!("CARGO_PKG_VERSION").into());
        values.insert("library_directory".into(), path_value(&self.paths.libraries));
        values.insert(
            "classpath_separator".into(),
            if cfg!(windows) { ";".into() } else { ":".into() },
        );
        values.insert("resolution_width".into(), "854".into());
        values.insert("resolution_height".into(), "480".into());
        values.insert("clientid".into(), String::new());
        values.insert("auth_xuid".into(), String::new());
        values.insert("user_properties".into(), "{}".into());
        values.insert("assets_index".into(), installed.asset_index_id.clone());
        values.insert("game_assets".into(), path_value(&self.paths.assets));
        values.insert("auth_session".into(), format!("token:0:{}", identity.uuid.hyphenated()));

        let features = HashMap::from([
            ("is_demo_user".to_owned(), false),
            ("has_custom_resolution".to_owned(), true),
            ("has_quick_plays_support".to_owned(), false),
            ("is_quick_play_singleplayer".to_owned(), false),
            ("is_quick_play_multiplayer".to_owned(), false),
            ("is_quick_play_realms".to_owned(), false),
        ]);

        let mut game_arguments = Vec::new();
        if let Some(arguments) = &details.arguments {
            for argument in &arguments.game {
                append_argument(argument, &values, &features, &mut game_arguments)?;
            }
        } else if let Some(legacy) = &details.minecraft_arguments {
            for argument in split_legacy_arguments(legacy)? {
                game_arguments.push(expand_placeholders(&argument, &values)?);
            }
        } else {
            return Err(FlmError::InvalidInput(format!(
                "Minecraft {} does not provide game launch arguments",
                details.id
            )));
        }

        let mut jvm_arguments = Vec::new();
        if let Some(arguments) =
            details.arguments.as_ref().and_then(|arguments| arguments.jvm.as_ref())
        {
            for argument in arguments {
                append_argument(argument, &values, &features, &mut jvm_arguments)?;
            }
        }

        // The process layer owns memory flags, the natives path and classpath.
        // Remove equivalent Mojang defaults to avoid duplicate/contradictory JVM options.
        jvm_arguments = normalize_jvm_arguments(jvm_arguments);
        if let (Some(logging_argument), Some(logging_file)) =
            (&installed.logging_argument, &installed.logging_file)
        {
            let mut logging_values = values.clone();
            logging_values.insert("path".into(), path_value(logging_file));
            jvm_arguments.push(expand_placeholders(logging_argument, &logging_values)?);
        }

        let (minimum_memory_mb, maximum_memory_mb) = resolve_memory_allocation(
            instance.memory_mb,
            self.minimum_memory_mb,
            self.maximum_memory_mb,
        )?;

        Ok(LaunchRequest {
            java_executable: java.executable.clone(),
            working_directory: game_dir,
            main_class: installed.main_class.clone(),
            classpath,
            natives_directory: installed.natives_directory.clone(),
            jvm_arguments,
            game_arguments,
            minimum_memory_mb,
            maximum_memory_mb,
        })
    }
}

fn resolve_memory_allocation(
    instance_memory_mb: u32,
    minimum_memory_mb: u32,
    maximum_memory_mb: u32,
) -> Result<(u32, u32)> {
    if !(512..=131_072).contains(&instance_memory_mb)
        || !(512..=131_072).contains(&minimum_memory_mb)
        || !(512..=131_072).contains(&maximum_memory_mb)
        || minimum_memory_mb > maximum_memory_mb
    {
        return Err(FlmError::InvalidInput("Invalid JVM memory limits".into()));
    }

    Ok((
        minimum_memory_mb,
        instance_memory_mb.clamp(minimum_memory_mb, maximum_memory_mb),
    ))
}

fn append_argument(
    value: &Value,
    substitutions: &HashMap<String, String>,
    features: &HashMap<String, bool>,
    output: &mut Vec<String>,
) -> Result<()> {
    match value {
        Value::String(value) => output.push(expand_placeholders(value, substitutions)?),
        Value::Object(object) => {
            if let Some(rules) = object.get("rules").and_then(Value::as_array)
                && !rules_allow(rules, features)
            {
                return Ok(());
            }
            let Some(value) = object.get("value") else {
                return Err(FlmError::InvalidInput(
                    "Minecraft argument object has no value".into(),
                ));
            };
            match value {
                Value::String(value) => output.push(expand_placeholders(value, substitutions)?),
                Value::Array(values) => {
                    for value in values {
                        let value = value.as_str().ok_or_else(|| {
                            FlmError::InvalidInput(
                                "Minecraft argument array contains a non-string value".into(),
                            )
                        })?;
                        output.push(expand_placeholders(value, substitutions)?);
                    }
                }
                _ => {
                    return Err(FlmError::InvalidInput(
                        "Minecraft argument value must be a string or an array of strings".into(),
                    ));
                }
            }
        }
        _ => {
            return Err(FlmError::InvalidInput(
                "Minecraft argument entry must be a string or an object".into(),
            ));
        }
    }
    Ok(())
}

fn rules_allow(rules: &[Value], features: &HashMap<String, bool>) -> bool {
    let mut allowed = false;
    for rule in rules {
        let Some(object) = rule.as_object() else {
            continue;
        };
        let os_matches = object.get("os").and_then(Value::as_object).is_none_or(|os| {
            os.get("name").and_then(Value::as_str).is_none_or(|name| name == "windows")
                && os.get("arch").and_then(Value::as_str).is_none_or(|arch| {
                    let is_64_bit = arch.contains("64");
                    let is_32_bit = arch.contains("86");
                    (!is_64_bit && !is_32_bit)
                        || (is_64_bit && cfg!(target_pointer_width = "64"))
                        || (is_32_bit && cfg!(target_pointer_width = "32"))
                })
                && os.get("version").and_then(Value::as_str).is_none_or(|pattern| {
                    Regex::new(pattern).is_ok_and(|regex| regex.is_match("10.0"))
                })
        });
        let features_match =
            object.get("features").and_then(Value::as_object).is_none_or(|required| {
                required.iter().all(|(name, required_value)| {
                    required_value.as_bool().is_some_and(|required_value| {
                        features.get(name).copied().unwrap_or(false) == required_value
                    })
                })
            });
        if os_matches && features_match {
            allowed = object
                .get("action")
                .and_then(Value::as_str)
                .is_some_and(|action| action == "allow");
        }
    }
    allowed
}

fn normalize_jvm_arguments(arguments: Vec<String>) -> Vec<String> {
    let mut normalized = Vec::new();
    let mut skip_next = false;
    for argument in arguments {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(argument.as_str(), "-cp" | "-classpath" | "--class-path") {
            skip_next = true;
            continue;
        }
        if argument == "${classpath}"
            || argument.starts_with("-Djava.library.path=")
            || argument.starts_with("-Xms")
            || argument.starts_with("-Xmx")
            || argument == "-XX:+UseG1GC"
        {
            continue;
        }
        normalized.push(argument);
    }
    normalized
}

fn expand_placeholders(value: &str, substitutions: &HashMap<String, String>) -> Result<String> {
    let mut result = String::with_capacity(value.len());
    let mut remaining = value;
    while let Some(start) = remaining.find("${") {
        result.push_str(&remaining[..start]);
        let after_start = &remaining[start + 2..];
        let end = after_start.find('}').ok_or_else(|| {
            FlmError::InvalidInput(format!("Unclosed Minecraft argument placeholder in {value}"))
        })?;
        let key = &after_start[..end];
        let replacement = substitutions.get(key).ok_or_else(|| {
            FlmError::InvalidInput(format!(
                "Unsupported Minecraft argument placeholder: ${{{key}}}"
            ))
        })?;
        result.push_str(replacement);
        remaining = &after_start[end + 1..];
    }
    result.push_str(remaining);
    Ok(result)
}

fn split_legacy_arguments(value: &str) -> Result<Vec<String>> {
    let mut output = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut characters = value.chars().peekable();

    while let Some(character) = characters.next() {
        if quote == Some('"') && character == '\\' {
            match characters.peek().copied() {
                Some('"') | Some('\\') => {
                    current.push(characters.next().expect("peeked character"));
                }
                _ => current.push('\\'),
            }
            continue;
        }

        match (character, quote) {
            ('"' | '\'', None) => quote = Some(character),
            (character, Some(expected)) if character == expected => quote = None,
            (character, None) if character.is_whitespace() => {
                if !current.is_empty() {
                    output.push(std::mem::take(&mut current));
                }
            }
            (character, _) => current.push(character),
        }
    }

    if quote.is_some() {
        return Err(FlmError::InvalidInput("Unterminated quoted legacy Minecraft argument".into()));
    }
    if !current.is_empty() {
        output.push(current);
    }
    Ok(output)
}
fn validate_username(username: &str) -> Result<()> {
    if !(3..=16).contains(&username.len())
        || !username.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(FlmError::InvalidInput(
            "Offline username must be 3–16 ASCII letters, digits or underscores".into(),
        ));
    }
    Ok(())
}

fn path_value(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_allocation_respects_global_limits_and_profile_request() {
        assert_eq!(
            resolve_memory_allocation(4096, 1024, 8192).expect("profile memory"),
            (1024, 4096)
        );
        assert_eq!(
            resolve_memory_allocation(16_384, 1024, 8192).expect("capped profile memory"),
            (1024, 8192)
        );
        assert_eq!(
            resolve_memory_allocation(512, 1024, 8192).expect("minimum profile memory"),
            (1024, 1024)
        );
        assert!(resolve_memory_allocation(4096, 8192, 4096).is_err());
    }

    #[test]
    fn legacy_argument_parser_preserves_quoted_spaces() {
        let args = split_legacy_arguments(
            r#"--username "Ferris Player" --gameDir "C:\Games\Minecraft" --demo"#,
        )
        .expect("legacy args");
        assert_eq!(
            args,
            ["--username", "Ferris Player", "--gameDir", r"C:\Games\Minecraft", "--demo"]
        );
    }

    #[test]
    fn legacy_argument_parser_preserves_backslashes_and_unescapes_quotes() {
        let args = split_legacy_arguments(r#"--gameDir "C:\Games\Minecraft" --name "A \"B\"""#)
            .expect("legacy args");
        assert_eq!(args, ["--gameDir", r"C:\Games\Minecraft", "--name", r#"A "B""#]);
    }

    #[test]
    fn rule_evaluation_respects_windows_and_features() {
        let features = HashMap::from([
            ("has_custom_resolution".to_owned(), true),
            ("is_demo_user".to_owned(), false),
        ]);
        let rules: Vec<Value> = serde_json::from_str(
            r#"[
                {"action":"allow"},
                {"action":"disallow","os":{"name":"osx"}},
                {"action":"allow","features":{"has_custom_resolution":true}}
            ]"#,
        )
        .expect("rules");
        assert!(rules_allow(&rules, &features));

        let denied: Vec<Value> =
            serde_json::from_str(r#"[{"action":"allow","features":{"is_demo_user":true}}]"#)
                .expect("rules");
        assert!(!rules_allow(&denied, &features));
    }

    #[test]
    fn placeholder_expansion_rejects_unknown_tokens() {
        let substitutions = HashMap::from([("version_name".to_owned(), "1.21.4".to_owned())]);
        assert_eq!(
            expand_placeholders("Version ${version_name}", &substitutions).expect("expand"),
            "Version 1.21.4"
        );
        assert!(expand_placeholders("${unknown}", &substitutions).is_err());
    }

    #[test]
    fn username_is_validated_without_normalization() {
        assert!(validate_username("Ferris_01").is_ok());
        assert!(validate_username("Too Long Username").is_err());
        assert!(validate_username("ab").is_err());
    }
}
