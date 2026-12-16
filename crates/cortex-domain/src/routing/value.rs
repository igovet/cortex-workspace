//! Routing value objects: Effort, Tier, Route.
use crate::kernel::DomainError;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 5] = [Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh, Effort::Max];
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
    pub fn clamp_to(self, floor: Effort, ceiling: Effort) -> Effort {
        self.max(floor).min(ceiling.max(floor))
    }
}
impl FromStr for Effort {
    type Err = DomainError;
    fn from_str(s: &str) -> Result<Self, DomainError> {
        Effort::ALL
            .into_iter()
            .find(|e| e.as_str() == s)
            .ok_or_else(|| DomainError::Invalid(format!("unknown effort `{s}`")))
    }
}
impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Light,
    Standard,
    Deep,
    Flagship,
}
impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Light => "light",
            Tier::Standard => "standard",
            Tier::Deep => "deep",
            Tier::Flagship => "flagship",
        }
    }
}
impl FromStr for Tier {
    type Err = DomainError;
    fn from_str(s: &str) -> Result<Self, DomainError> {
        match s {
            "light" => Ok(Tier::Light),
            "standard" => Ok(Tier::Standard),
            "deep" => Ok(Tier::Deep),
            "flagship" => Ok(Tier::Flagship),
            _ => Err(DomainError::Invalid(format!("unknown tier `{s}`"))),
        }
    }
}
impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A concrete engine/model/effort selection. Engine and model are never empty.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawRoute")]
pub struct Route {
    engine: String,
    model: String,
    effort: Effort,
}

#[derive(Deserialize)]
struct RawRoute {
    engine: String,
    model: String,
    effort: Effort,
}
impl TryFrom<RawRoute> for Route {
    type Error = DomainError;
    fn try_from(r: RawRoute) -> Result<Self, DomainError> {
        Route::new(r.engine, r.model, r.effort)
    }
}

impl Route {
    pub fn new(engine: impl Into<String>, model: impl Into<String>, effort: Effort) -> Result<Self, DomainError> {
        let (engine, model) = (engine.into(), model.into());
        if engine.trim().is_empty() || model.trim().is_empty() {
            return Err(DomainError::Invalid("route engine and model must not be empty".into()));
        }
        Ok(Self { engine, model, effort })
    }
    pub fn engine(&self) -> &str {
        &self.engine
    }
    pub fn model(&self) -> &str {
        &self.model
    }
    pub fn effort(&self) -> Effort {
        self.effort
    }
    /// `engine/model`
    pub fn key(&self) -> String {
        format!("{}/{}", self.engine, self.model)
    }
}
impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}:{}", self.engine, self.model, self.effort)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn effort_order_parse_clamp() {
        assert!(Effort::Low < Effort::Medium && Effort::Xhigh < Effort::Max);
        assert_eq!("xhigh".parse::<Effort>().unwrap(), Effort::Xhigh);
        assert!("turbo".parse::<Effort>().is_err());
        assert_eq!(Effort::Low.clamp_to(Effort::Medium, Effort::High), Effort::Medium);
        assert_eq!(Effort::Max.clamp_to(Effort::Medium, Effort::High), Effort::High);
        // ceiling below floor: floor wins
        assert_eq!(Effort::Low.clamp_to(Effort::High, Effort::Medium), Effort::High);
    }
    #[test]
    fn tier_parse_order() {
        assert!(Tier::Light < Tier::Flagship);
        assert_eq!("deep".parse::<Tier>().unwrap(), Tier::Deep);
        assert!("huge".parse::<Tier>().is_err());
    }
    #[test]
    fn route_invariants() {
        assert!(Route::new("", "m", Effort::Low).is_err());
        assert!(Route::new("e", " ", Effort::Low).is_err());
        let r = Route::new("e", "m", Effort::High).unwrap();
        assert_eq!(r.key(), "e/m");
        assert_eq!(r.to_string(), "e/m:high");
        let back: Route = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back, r);
        assert!(serde_json::from_str::<Route>(r#"{"engine":"","model":"m","effort":"low"}"#).is_err());
    }
}
