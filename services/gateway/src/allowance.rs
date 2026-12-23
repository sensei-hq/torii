//! What a self-serve org starts with (DECISIONS §12 (c)).
//!
//! `POST /rpc/orgs/create` seeds the new org's root budget with a **finite** hard cap, never an
//! uncapped one. The amount is an operator setting, [`NEW_ORG_ROOT_CAP_VAR`], and defaults to $0:
//! the org's owner raises it in Budgets to the spend they intend.

use std::fmt;

/// Operator setting: the hard cap, in USD, on a new self-serve org's root budget. Unset: 0.
pub const NEW_ORG_ROOT_CAP_VAR: &str = "TORII_NEW_ORG_ROOT_CAP_USD";

/// The budget a new self-serve org is created with.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NewOrgDefaults {
    /// The hard cap on the org's root budget node, in USD. Always finite and non-negative.
    pub root_cap_usd: f64,
}

impl NewOrgDefaults {
    /// Parse the setting's raw value. Absent or blank is $0. A value that is not a finite,
    /// non-negative number is refused with the reason, so the caller can fall back to $0 rather
    /// than start an org on a cap the operator did not mean.
    pub fn parse(root_cap: Option<&str>) -> Result<Self, String> {
        Ok(Self {
            root_cap_usd: parse_usd(NEW_ORG_ROOT_CAP_VAR, root_cap)?,
        })
    }

    /// Read the settings from the process environment. An invalid value is logged and read as
    /// $0.
    pub fn from_env() -> Self {
        Self::parse(std::env::var(NEW_ORG_ROOT_CAP_VAR).ok().as_deref()).unwrap_or_else(|e| {
            tracing::error!("{e}; new orgs start with a $0 root budget");
            Self::default()
        })
    }
}

impl fmt::Display for NewOrgDefaults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "new orgs: root budget ${}", self.root_cap_usd)
    }
}

/// A finite, non-negative USD amount from an operator setting; absent or blank is 0.
fn parse_usd(var: &str, raw: Option<&str>) -> Result<f64, String> {
    let raw = raw.unwrap_or_default().trim();
    if raw.is_empty() {
        return Ok(0.0);
    }
    match raw.parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => Ok(v),
        _ => Err(format!(
            "{var}={raw:?} is not a finite, non-negative USD amount"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_org_root_cap_is_zero_unless_the_operator_sets_one() {
        assert_eq!(NewOrgDefaults::parse(None).unwrap().root_cap_usd, 0.0);
        assert_eq!(NewOrgDefaults::parse(Some("  ")).unwrap().root_cap_usd, 0.0);
        assert_eq!(
            NewOrgDefaults::parse(Some("25")).unwrap().root_cap_usd,
            25.0
        );
        assert_eq!(
            NewOrgDefaults::parse(Some(" 2.5 ")).unwrap().root_cap_usd,
            2.5
        );
    }

    #[test]
    fn a_new_org_root_cap_is_never_infinite_negative_or_unreadable() {
        for raw in ["inf", "-1", "NaN", "ten", "1e999"] {
            assert!(
                NewOrgDefaults::parse(Some(raw)).is_err(),
                "{raw:?} must be refused"
            );
        }
    }
}
