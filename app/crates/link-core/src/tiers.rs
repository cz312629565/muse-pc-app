//! Permission tiers, enforced by the device core (A10). The agent
//! can ask; only the user's stored tiers decide. `Ask` in the
//! headless dev harness resolves to a refusal naming the missing
//! console; in the product it raises an authorization slip
//! (UI_DESIGN.md) and waits for the user.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Allow,
    Ask,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Exec,
    FileRead,
    FileWrite,
    Gui,
    /// Local-model inference (model.infer): fixed endpoint/model
    /// on-device, no tools, no forwarding. Allow by default.
    ModelInfer,
}

impl Capability {
    pub fn as_str(&self) -> &'static str {
        match self {
            Capability::Exec => "exec",
            Capability::FileRead => "file_read",
            Capability::FileWrite => "file_write",
            Capability::Gui => "gui",
            Capability::ModelInfer => "model_infer",
        }
    }
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "exec" => Some(Capability::Exec),
            "file_read" => Some(Capability::FileRead),
            "file_write" => Some(Capability::FileWrite),
            "gui" => Some(Capability::Gui),
            "model_infer" => Some(Capability::ModelInfer),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tiers {
    map: HashMap<Capability, Tier>,
}

impl Default for Tiers {
    /// Product defaults (DESIGN.md section 7): reads allowed,
    /// execution and writes ask first.
    fn default() -> Self {
        let mut map = HashMap::new();
        map.insert(Capability::FileRead, Tier::Allow);
        map.insert(Capability::Exec, Tier::Ask);
        map.insert(Capability::FileWrite, Tier::Ask);
        map.insert(Capability::Gui, Tier::Ask);
        map.insert(Capability::ModelInfer, Tier::Allow);
        Self { map }
    }
}

impl Tiers {
    pub fn get(&self, cap: Capability) -> Tier {
        // Fallback is the product default for the capability, not
        // blanket Ask: a tiers.json written before ModelInfer
        // existed must not silently turn the Allow-default local
        // inference interface into an approval prompt.
        self.map.get(&cap).copied().unwrap_or(match cap {
            Capability::FileRead | Capability::ModelInfer => Tier::Allow,
            _ => Tier::Ask,
        })
    }
    pub fn set(&mut self, cap: Capability, tier: Tier) {
        self.map.insert(cap, tier);
    }
    /// Gate a capability. Err carries the user-facing reason.
    pub fn check(&self, cap: Capability) -> Result<(), String> {
        match self.get(cap) {
            Tier::Allow => Ok(()),
            Tier::Never => Err(format!("refused: {cap:?} is set to Never on this PC")),
            Tier::Ask => Err(format!(
                "approval required: {cap:?} is set to Ask and no console decision was supplied"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_infer_defaults_allow_even_without_stored_tier() {
        // tiers.json from before ModelInfer existed: empty map.
        let tiers = Tiers { map: HashMap::new() };
        assert_eq!(tiers.get(Capability::ModelInfer), Tier::Allow);
        assert!(tiers.check(Capability::ModelInfer).is_ok());
        // Other defaults unchanged.
        assert_eq!(tiers.get(Capability::Exec), Tier::Ask);
        assert_eq!(tiers.get(Capability::FileRead), Tier::Allow);
        assert_eq!(Tiers::default().get(Capability::ModelInfer), Tier::Allow);
    }

    #[test]
    fn model_infer_never_refuses_and_round_trips() {
        let mut tiers = Tiers::default();
        tiers.set(Capability::ModelInfer, Tier::Never);
        assert!(tiers.check(Capability::ModelInfer).is_err());
        assert_eq!(Capability::ModelInfer.as_str(), "model_infer");
        assert_eq!(
            Capability::from_str("model_infer"),
            Some(Capability::ModelInfer)
        );
    }
}
