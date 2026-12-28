use std::collections::HashMap;

use launcher_platform::{ArchKind, OsKind, PlatformInfo};

use crate::model::{OsRule, OsVersionRange, Rule, RuleAction};

#[derive(Debug)]
pub struct RuleContext<'a> {
    pub platform: &'a PlatformInfo,
    pub features: &'a HashMap<String, bool>,
}

impl<'a> RuleContext<'a> {
    pub fn new(platform: &'a PlatformInfo, features: &'a HashMap<String, bool>) -> Self {
        Self { platform, features }
    }

    pub fn matches(&self, rules: &[Rule]) -> bool {
        if rules.is_empty() {
            return true;
        }

        let mut allowed = false;
        for rule in rules {
            if self.rule_matches(rule) {
                allowed = rule.action == RuleAction::Allow;
            }
        }
        allowed
    }

    fn rule_matches(&self, rule: &Rule) -> bool {
        if let Some(os) = &rule.os {
            if !self.os_matches(os) {
                return false;
            }
        }
        if let Some(features) = &rule.features {
            for (name, expected) in features {
                if self.features.get(name).copied().unwrap_or(false) != *expected {
                    return false;
                }
            }
        }
        true
    }

    fn os_matches(&self, rule: &OsRule) -> bool {
        if let Some(name) = &rule.name {
            if name != self.platform.os.minecraft_name() {
                return false;
            }
        }

        if let Some(arch) = &rule.arch {
            let matches = match arch.as_str() {
                "x86" => self.platform.arch == ArchKind::X86,
                "arm64" | "aarch64" => self.platform.arch == ArchKind::Arm64,
                "x64" | "x86_64" | "amd64" => self.platform.arch == ArchKind::X86_64,
                _ => false,
            };
            if !matches {
                return false;
            }
        }

        if let Some(version) = &rule.version {
            let Some(current) = self.platform.os_version.as_deref() else {
                return false;
            };
            let Ok(pattern) = regex::Regex::new(version) else {
                return false;
            };
            if !pattern.is_match(current) {
                return false;
            }
        }

        if let Some(range) = &rule.version_range {
            if !self.version_range_matches(range) {
                return false;
            }
        }

        true
    }

    fn version_range_matches(&self, range: &OsVersionRange) -> bool {
        let Some(current) = self.platform.os_version.as_deref() else {
            return false;
        };
        let current = parse_version(current);
        if let Some(min) = &range.min {
            if compare_versions(&current, &parse_version(min)).is_lt() {
                return false;
            }
        }
        if let Some(max) = &range.max {
            if compare_versions(&current, &parse_version(max)).is_gt() {
                return false;
            }
        }
        true
    }
}

fn parse_version(value: &str) -> Vec<u64> {
    let mut components = Vec::new();
    let mut current = String::new();
    for ch in value.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if !current.is_empty() {
            components.push(current.parse().unwrap_or(0));
            current.clear();
        }
    }
    if !current.is_empty() {
        components.push(current.parse().unwrap_or(0));
    }
    if components.is_empty() {
        components.push(0);
    }
    components
}

fn compare_versions(left: &[u64], right: &[u64]) -> std::cmp::Ordering {
    let length = left.len().max(right.len());
    for index in 0..length {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        match a.cmp(&b) {
            std::cmp::Ordering::Equal => continue,
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

pub fn default_features() -> HashMap<String, bool> {
    HashMap::from([
        ("is_demo_user".to_owned(), false),
        ("has_custom_resolution".to_owned(), false),
        ("has_quick_plays_support".to_owned(), false),
        ("is_quick_play_singleplayer".to_owned(), false),
        ("is_quick_play_multiplayer".to_owned(), false),
        ("is_quick_play_realms".to_owned(), false),
    ])
}

pub fn os_name_is(platform: &PlatformInfo, name: &str) -> bool {
    matches!(
        (platform.os, name),
        (OsKind::Windows, "windows") | (OsKind::MacOs, "osx") | (OsKind::Linux, "linux")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows_platform() -> PlatformInfo {
        PlatformInfo {
            os: OsKind::Windows,
            arch: ArchKind::X86_64,
            os_version: Some("11".into()),
            total_memory_bytes: 0,
        }
    }

    #[test]
    fn disallow_rule_overrides_allow() {
        let platform = windows_platform();
        let features = default_features();
        let context = RuleContext::new(&platform, &features);
        let rules = vec![
            Rule {
                action: RuleAction::Allow,
                os: None,
                features: None,
            },
            Rule {
                action: RuleAction::Disallow,
                os: Some(OsRule {
                    name: Some("windows".into()),
                    ..Default::default()
                }),
                features: None,
            },
        ];
        assert!(!context.matches(&rules));
    }

    #[test]
    fn windows_version_range_selects_modern_rule() {
        let platform = windows_platform();
        let features = default_features();
        let context = RuleContext::new(&platform, &features);
        let rule = Rule {
            action: RuleAction::Allow,
            os: Some(OsRule {
                name: Some("windows".into()),
                version_range: Some(OsVersionRange {
                    min: Some("10.0.17134".into()),
                    max: None,
                }),
                ..Default::default()
            }),
            features: None,
        };
        assert!(context.matches(&[rule]));
    }
}
