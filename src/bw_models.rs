//! Bowers & Wilkins model classes.
//!
//! B&W headphones share one BLE GATT RPC service, but firmware differs in two
//! protocol details that matter for safety and functionality:
//!
//! * **ANC wire values** — `OriginalPx8` models (Px8 original, Px7 S2, Px7 S2e)
//!   use off=1 / anc=2 / transparency=3 and reject 0 with device error 6.
//!   `Standard` models (Px7 S3, Px8 S2, Px8 S3, Pi5..Pi8) use off=0 / anc=1 /
//!   transparency=2.
//! * **Equalizer** — Px7 S2, Px7 S2e and Px8 (original) have 2-band bass/treble
//!   (`0x04:0x17/0x19`). Px7 S3 (and, conservatively, Px8 S2 / S3) use the
//!   5-band equalizer (`0x04:0x29`). Sending 5-band commands to a Px7 S2e, or
//!   sending wire 0 to it, is forbidden.
//!
//! The BLE advertising name of B&W headphones is often the generic `LE_BWHP`,
//! so the model is resolved from several hints in priority order: an explicit
//! user selection, the advertised name, and Windows audio endpoint names
//! (which usually carry the marketing name). When no hint identifies a model
//! we assume the Px7 S2e class, which is the safest profile (wire 0 and 5-band
//! commands stay blocked).

use crate::protocols::bw::{parse_bw_level, BwAncWireProfile};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BwModelClass {
    /// Px8 (original), Px7 S2, Px7 S2e: ANC 1/2/3, 2-band tone, no 5-band, wire 0 forbidden.
    OriginalPx8,
    /// Px7 S3, Px8 S2, Px8 S3: ANC 0/1/2, 5-band EQ.
    FiveBand,
    /// Pi5, Pi6, Pi7, Pi8: ANC 0/1/2, 2-band tone.
    InEar,
}

impl BwModelClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OriginalPx8 => "original_px8",
            Self::FiveBand => "five_band",
            Self::InEar => "in_ear",
        }
    }

    pub fn anc_profile(self) -> BwAncWireProfile {
        match self {
            Self::OriginalPx8 => BwAncWireProfile::OriginalPx8,
            Self::FiveBand | Self::InEar => BwAncWireProfile::Standard,
        }
    }

    /// Px7 S2/S2e/Px8 must never receive ANC wire value 0.
    pub fn allows_wire_zero(self) -> bool {
        !matches!(self, Self::OriginalPx8)
    }

    pub fn allows_five_band(self) -> bool {
        matches!(self, Self::FiveBand)
    }

    pub fn uses_tone(self) -> bool {
        !matches!(self, Self::FiveBand)
    }

    /// Model shown when the advertisement is generic and no other hint exists.
    pub fn default_model(self) -> &'static str {
        match self {
            Self::OriginalPx8 => "Px7 S2e",
            Self::FiveBand => "Px7 S3",
            Self::InEar => "Pi7",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::OriginalPx8 => "Px8 / Px7 S2 / Px7 S2e class (ANC 1/2/3, 2-band tone)",
            Self::FiveBand => "Px7 S3 / Px8 S2 / Px8 S3 class (ANC 0/1/2, 5-band EQ)",
            Self::InEar => "Pi5 / Pi6 / Pi7 / Pi8 class (ANC 0/1/2, 2-band tone)",
        }
    }
}

fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Extracts a canonical marketing model name from free text such as
/// `"Bowers & Wilkins Px7 S2"`, `"LE_BWHP"`, or `"px8s3"`.
pub fn canonical_model(hint: &str) -> Option<&'static str> {
    let n = norm(hint);
    if n.is_empty() {
        return None;
    }
    // Longest/most specific first.
    if n.contains("px7s3") {
        Some("Px7 S3")
    } else if n.contains("px8s3") {
        Some("Px8 S3")
    } else if n.contains("px8s2") {
        Some("Px8 S2")
    } else if n.contains("px7s2e") {
        Some("Px7 S2e")
    } else if n.contains("px7s2") {
        Some("Px7 S2")
    } else if n.contains("px8") {
        Some("Px8")
    } else if n.contains("pi5") {
        Some("Pi5")
    } else if n.contains("pi6") {
        Some("Pi6")
    } else if n.contains("pi7") {
        Some("Pi7")
    } else if n.contains("pi8") {
        Some("Pi8")
    } else {
        None
    }
}

pub fn class_for_model(model: &str) -> Option<BwModelClass> {
    match canonical_model(model)? {
        "Px7 S3" | "Px8 S2" | "Px8 S3" => Some(BwModelClass::FiveBand),
        "Px7 S2e" | "Px7 S2" | "Px8" => Some(BwModelClass::OriginalPx8),
        "Pi5" | "Pi6" | "Pi7" | "Pi8" => Some(BwModelClass::InEar),
        _ => None,
    }
}

/// Resolves the protocol class from hints ordered by priority (explicit user
/// selection, advertised BLE name, Windows endpoint names). Returns the class
/// and the canonical model if any hint identified one. Unknown/generic hints
/// fall back to the Px7 S2e-safe [`BwModelClass::OriginalPx8`].
pub fn resolve_from_hints(hints: &[String]) -> (BwModelClass, Option<&'static str>) {
    for h in hints {
        if let Some(model) = canonical_model(h) {
            if let Some(class) = class_for_model(model) {
                return (class, Some(model));
            }
        }
    }
    (BwModelClass::OriginalPx8, None)
}

/// ANC wire values that may be sent for a model class.
pub fn anc_wire_is_allowed(class: BwModelClass, profile: BwAncWireProfile, wire: u8) -> bool {
    if !class.allows_wire_zero() && wire == 0 {
        return false;
    }
    match profile {
        BwAncWireProfile::Standard => wire <= 2,
        BwAncWireProfile::OriginalPx8 => (1..=3).contains(&wire),
    }
}

/// Planned equalizer update, routed by the connected model class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EqPlan {
    /// 2-band tone controls (Px7 S2/S2e, Px8 original, Pi series).
    Tone {
        bass: Option<i32>,
        treble: Option<i32>,
    },
    /// 5-band equalizer (Px7 S3, Px8 S2/S3).
    FiveBand(Vec<i32>),
}

/// Pure planner for the Px7 S2e 2-band tone controls. Returns `(bass, treble)` updates.
/// 5-band input (3, 4, or 5+ numeric tokens) is rejected.
pub fn plan_tone_args(args: &str) -> Result<(Option<i32>, Option<i32>), String> {
    let args_trim = args.trim();
    if args_trim.is_empty() {
        return Ok((None, None));
    }
    let lower = args_trim.to_lowercase();
    let is_reset = lower == "flat" || lower == "reset" || lower == "off";
    if is_reset {
        return Ok((Some(0), Some(0)));
    }
    let tokens: Vec<&str> = args_trim
        .split(|c: char| c.is_whitespace() || c == ',' || c == ':' || c == '=')
        .filter(|s| !s.is_empty())
        .collect();
    let has_labeled = tokens.iter().any(|t| {
        let l = t.to_lowercase();
        l == "bass" || l == "treble"
    });
    let mut bass = None;
    let mut treble = None;
    if has_labeled {
        let mut i = 0;
        let mut bad: Vec<&str> = Vec::new();
        while i < tokens.len() {
            let tok = tokens[i].to_lowercase();
            if tok == "bass" && i + 1 < tokens.len() {
                match parse_bw_level(tokens[i + 1]) {
                    Some(v) => bass = Some(v),
                    None => bad.push(tokens[i + 1]),
                }
                i += 2;
            } else if tok == "treble" && i + 1 < tokens.len() {
                match parse_bw_level(tokens[i + 1]) {
                    Some(v) => treble = Some(v),
                    None => bad.push(tokens[i + 1]),
                }
                i += 2;
            } else {
                if tok != "bass" && tok != "treble" {
                    bad.push(tokens[i]);
                }
                i += 1;
            }
        }
        if bass.is_none() && treble.is_none() {
            return Err(format!(
                "Invalid tone arguments '{}'. Use e.g. 'bass 2 treble -1' (dB, -6..+6).",
                args_trim
            ));
        }
        Ok((bass, treble))
    } else {
        let nums: Vec<i32> = tokens.iter().filter_map(|t| parse_bw_level(t)).collect();
        match nums.len() {
            5 if tokens.len() == 5 => Err(
                "Connected B&W headphone supports 2-band Bass/Treble tone controls, not 5-band EQ."
                    .to_string(),
            ),
            4 => Err(format!(
                "'{}' looks like a 5-band EQ. The Px7 S2e only supports 2-band bass/treble (e.g. 'bass 2 treble -1').",
                args_trim
            )),
            2 if tokens.len() == 2 => Ok((Some(nums[0]), Some(nums[1]))),
            1 if tokens.len() == 1 => {
                if nums[0] == 0 {
                    Ok((Some(0), Some(0)))
                } else {
                    Ok((Some(nums[0]), None))
                }
            }
            3 if tokens.len() == 3 => Err(format!(
                "'{}' looks like a 5-band EQ. The Px7 S2e only supports 2-band bass/treble.",
                args_trim
            )),
            _ => Err(format!(
                "Invalid equalizer arguments '{}'. Use e.g. 'bass 2 treble -1' or 'flat'.",
                args_trim
            )),
        }
    }
}

fn tokenize(args: &str) -> Vec<&str> {
    args.trim()
        .split(|c: char| c.is_whitespace() || c == ',' || c == ':' || c == '=')
        .filter(|s| !s.is_empty())
        .collect()
}

/// Plans an equalizer update for the given model class.
pub fn plan_eq_args(args: &str, class: BwModelClass) -> Result<Option<EqPlan>, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !class.allows_five_band() {
        return plan_tone_args(trimmed).map(|(bass, treble)| Some(EqPlan::Tone { bass, treble }));
    }
    let lower = trimmed.to_lowercase();
    if lower == "flat" || lower == "reset" || lower == "off" {
        return Ok(Some(EqPlan::FiveBand(vec![0; 5])));
    }
    let tokens = tokenize(trimmed);
    if tokens
        .iter()
        .any(|t| matches!(t.to_lowercase().as_str(), "bass" | "treble"))
    {
        return Err(
            "This Bowers & Wilkins model uses a 5-band equalizer, not bass/treble. Pass five gains in dB (e.g. 'eq 1 0 -1 0 1') or 'eq flat'."
                .to_string(),
        );
    }
    let nums: Option<Vec<i32>> = tokens.iter().map(|t| parse_bw_level(t)).collect();
    match nums {
        Some(bands) if bands.len() == 5 => Ok(Some(EqPlan::FiveBand(bands))),
        Some(bands) => Err(format!(
            "This Bowers & Wilkins model uses a 5-band equalizer: got {} gain(s) from '{}'. Pass exactly five values in dB (-6..+6), e.g. 'eq 1 0 -1 0 1'.",
            bands.len(),
            trimmed
        )),
        None => Err(format!(
            "Invalid equalizer arguments '{}'. Use 'eq 1 0 -1 0 1' (five gains in dB) or 'eq flat'.",
            trimmed
        )),
    }
}

/// Normalizes an explicit model selector such as `"px7 s3"` or `"Px8"` into
/// the canonical name, or `None` when the selector is not a model name.
pub fn explicit_model_hint(selector: &str) -> Option<&'static str> {
    let n = norm(selector);
    if n == "bw" || n == "bowerswilkins" || n == "bowers" || n == "bwhp" || n == "auto" || n == "px7" {
        return None;
    }
    canonical_model(selector)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_models_parse() {
        assert_eq!(canonical_model("Bowers & Wilkins Px7 S2e"), Some("Px7 S2e"));
        assert_eq!(canonical_model("Speakers (Bowers & Wilkins Px7 S2)"), Some("Px7 S2"));
        assert_eq!(canonical_model("Px8"), Some("Px8"));
        assert_eq!(canonical_model("LE_BWHP"), None);
        assert_eq!(canonical_model("PX8S3"), Some("Px8 S3"));
        assert_eq!(canonical_model("px7 s3"), Some("Px7 S3"));
        assert_eq!(canonical_model("Pi8"), Some("Pi8"));
        assert_eq!(canonical_model("AirPods Pro 3"), None);
    }

    #[test]
    fn classes_match_protocol_table() {
        assert_eq!(class_for_model("Px7 S2e"), Some(BwModelClass::OriginalPx8));
        assert_eq!(class_for_model("Px7 S2"), Some(BwModelClass::OriginalPx8));
        assert_eq!(class_for_model("Px8"), Some(BwModelClass::OriginalPx8));
        assert_eq!(class_for_model("Px7 S3"), Some(BwModelClass::FiveBand));
        assert_eq!(class_for_model("Px8 S2"), Some(BwModelClass::FiveBand));
        assert_eq!(class_for_model("Px8 S3"), Some(BwModelClass::FiveBand));
        assert_eq!(class_for_model("Pi7"), Some(BwModelClass::InEar));
        assert_eq!(class_for_model("Pi8"), Some(BwModelClass::InEar));
    }

    #[test]
    fn hint_priority_and_safe_default() {
        // Explicit user choice wins over the generic advertisement / endpoint.
        let hints = vec![
            "Px7 S3".to_string(),
            "LE_BWHP".to_string(),
            "Speakers (Bowers & Wilkins Px7 S2)".to_string(),
        ];
        assert_eq!(resolve_from_hints(&hints), (BwModelClass::FiveBand, Some("Px7 S3")));
        // Generic only -> Px7 S2e-safe class.
        let hints = vec!["LE_BWHP".to_string()];
        assert_eq!(resolve_from_hints(&hints), (BwModelClass::OriginalPx8, None));
        // Endpoint hint identifies the class.
        let hints = vec!["LE_BWHP".to_string(), "Bowers & Wilkins Px8".to_string()];
        assert_eq!(resolve_from_hints(&hints), (BwModelClass::OriginalPx8, Some("Px8")));
    }

    #[test]
    fn wire_zero_rules_are_class_based() {
        use BwAncWireProfile::*;
        assert!(!anc_wire_is_allowed(BwModelClass::OriginalPx8, OriginalPx8, 0));
        assert!(!anc_wire_is_allowed(BwModelClass::OriginalPx8, Standard, 0));
        assert!(anc_wire_is_allowed(BwModelClass::OriginalPx8, OriginalPx8, 1));
        assert!(anc_wire_is_allowed(BwModelClass::FiveBand, Standard, 0));
        assert!(anc_wire_is_allowed(BwModelClass::InEar, Standard, 0));
        assert!(!anc_wire_is_allowed(BwModelClass::InEar, OriginalPx8, 0));
    }

    #[test]
    fn eq_plan_by_class() {
        // Tone class rejects 5-band input.
        assert!(plan_eq_args("0 1 2 1 0", BwModelClass::OriginalPx8).is_err());
        assert_eq!(
            plan_eq_args("bass 2 treble -1", BwModelClass::OriginalPx8).unwrap(),
            Some(EqPlan::Tone { bass: Some(20), treble: Some(-10) })
        );
        // Five-band class takes exactly five gains.
        assert_eq!(
            plan_eq_args("1 0 -1 0 1", BwModelClass::FiveBand).unwrap(),
            Some(EqPlan::FiveBand(vec![10, 0, -10, 0, 10]))
        );
        assert_eq!(
            plan_eq_args("flat", BwModelClass::FiveBand).unwrap(),
            Some(EqPlan::FiveBand(vec![0; 5]))
        );
        assert!(plan_eq_args("bass 2 treble -1", BwModelClass::FiveBand).is_err());
        assert!(plan_eq_args("1 2 3", BwModelClass::FiveBand).is_err());
        assert!(plan_eq_args("0 1 2 1 0", BwModelClass::InEar).is_err());
    }

    #[test]
    fn explicit_selector_hints() {
        assert_eq!(explicit_model_hint("Px7 S3"), Some("Px7 S3"));
        assert_eq!(explicit_model_hint("Px8 S2"), Some("Px8 S2"));
        assert_eq!(explicit_model_hint("auto"), None);
        assert_eq!(explicit_model_hint("LE_BWHP"), None);
        assert_eq!(explicit_model_hint("b&w"), None);
        assert_eq!(explicit_model_hint("px7"), None);
    }
}
