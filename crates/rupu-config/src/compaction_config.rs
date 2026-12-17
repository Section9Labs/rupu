//! `[compaction]` section of `config.toml` — how context compaction sizes
//! the summariser requests it sends.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionConfig {
    /// Most input tokens one compaction summariser request may carry. A
    /// history whose summarised part is larger is summarised in several
    /// passes, each carrying the running summary and the next slice of the
    /// conversation. The effective cap is never above the model's
    /// compaction threshold. Unset ⇒ the compaction threshold alone.
    /// `0` is read as unset.
    pub summary_input_max_tokens: Option<u64>,
}

impl CompactionConfig {
    /// [`Self::summary_input_max_tokens`], with `0` read as unset.
    pub fn summary_input_cap(&self) -> Option<u64> {
        self.summary_input_max_tokens.filter(|n| *n > 0)
    }
}

#[cfg(test)]
mod tests {
    use crate::Config;

    #[test]
    fn compaction_section_parses() {
        let cfg: Config =
            toml::from_str("[compaction]\nsummary_input_max_tokens = 120000\n").unwrap();
        assert_eq!(cfg.compaction.summary_input_max_tokens, Some(120_000));
        assert_eq!(cfg.compaction.summary_input_cap(), Some(120_000));
        assert!(toml::from_str::<Config>("[compaction]\nbogus = 1\n").is_err());
    }

    #[test]
    fn compaction_section_defaults_to_unset() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.compaction.summary_input_cap(), None);
        let cfg: Config = toml::from_str("[compaction]\nsummary_input_max_tokens = 0\n").unwrap();
        assert_eq!(cfg.compaction.summary_input_cap(), None);
    }
}
