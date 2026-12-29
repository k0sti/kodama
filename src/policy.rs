//! A person's rules for outside actions, kept in a file the agent can't change.
//!
//! ```yaml
//! kota: allow              # a whole tool set
//! kota/send_mail: confirm  # one tool
//! run: deny                # shell commands
//! default: confirm         # everything else
//! ```
use serde::Deserialize;
use std::{collections::BTreeMap, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rule {
    Allow,
    Confirm,
    Deny,
}

#[derive(Debug, Clone, Default)]
pub struct Policy(BTreeMap<String, Rule>);

impl Policy {
    pub fn parse(text: &str) -> Result<Self, String> {
        let rules: BTreeMap<String, Rule> =
            serde_saphyr::from_str(text).map_err(|e| e.to_string())?;
        for name in rules.keys() {
            let parts: Vec<_> = name.split('/').collect();
            if parts.len() > 2 || parts.iter().any(|p| p.trim().is_empty() || p.contains('*')) {
                return Err(format!(
                    "'{name}' is not a rule, use SERVER, SERVER/TOOL, run or default"
                ));
            }
        }
        Ok(Self(rules))
    }

    /// Read the rules. A file that can't be used blocks everything, because
    /// the person clearly wanted some limit.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|text| Self::parse(&text))
            .unwrap_or_else(|problem| {
                eprintln!(
                    "[kodama] all outside actions are blocked, {}: {problem}",
                    path.display()
                );
                Self([("default".to_string(), Rule::Deny)].into())
            })
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The closest rule for a tool, or for commands with `run` and no tool.
    pub(crate) fn rule(&self, server: &str, tool: &str) -> Option<Rule> {
        let find = |name: &str| self.0.get(name).copied();
        find(&format!("{server}/{tool}"))
            .or_else(|| find(server))
            .or_else(|| find("default"))
    }

    /// Whether nothing of a tool set can be used, so that it isn't shown.
    pub(crate) fn hides(&self, server: &str) -> bool {
        let start = format!("{server}/");
        self.rule(server, "") == Some(Rule::Deny)
            && !self
                .0
                .iter()
                .any(|(name, rule)| name.starts_with(&start) && *rule != Rule::Deny)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_closest_rule_wins_and_bad_files_block_everything() {
        let policy = Policy::parse(
            "default: confirm\nkota: allow\nkota/send_mail: deny\nweb: deny\nweb/fetch: allow\nrun: deny\nx: deny",
        )
        .unwrap();
        assert_eq!(policy.rule("kota", "read_note"), Some(Rule::Allow));
        assert_eq!(policy.rule("kota", "send_mail"), Some(Rule::Deny));
        assert_eq!(policy.rule("other", "tool"), Some(Rule::Confirm));
        assert_eq!(policy.rule("run", ""), Some(Rule::Deny));
        assert!(!policy.hides("web") && policy.hides("x") && !policy.hides("kota"));
        for bad in [
            "kota: maybe",
            "a/b/c: allow",
            "kota/*: allow",
            "- kota",
            "kota: deny\nkota: allow",
        ] {
            assert!(Policy::parse(bad).is_err(), "{bad}");
        }
        let missing = Policy::load(Path::new("/nonexistent/policy.yaml"));
        assert_eq!(missing.rule("run", ""), Some(Rule::Deny));
    }
}
