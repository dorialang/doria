use crate::collections::HashMap;

use crate::source::Span;
use crate::types::ResolvedType;

/// Ordered by source position, so a statement's effects are one range.
pub type EffectSiteMap = std::collections::BTreeMap<Span, Vec<ResolvedType>>;

pub(crate) fn effect_sites_within(
    sites: &EffectSiteMap,
    outer: Span,
) -> impl Iterator<Item = (&Span, &Vec<ResolvedType>)> {
    let first = Span {
        end: outer.start,
        expansion: Default::default(),
        ..outer
    };
    sites
        .range(first..)
        .take_while(move |(span, _)| span.source == outer.source && span.start <= outer.end)
        .filter(move |(span, _)| outer.contains(**span))
}
pub type CatchTypeMap = HashMap<Span, ResolvedType>;

/// Checked nominal coverage of a protected effect by a particular catch.
/// Partial coverage keeps the unmatched path alive as well as the handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatchCoverage {
    None,
    Partial,
    Complete,
}

pub type CatchCoverageMap = HashMap<Span, HashMap<ResolvedType, CatchCoverage>>;

pub(crate) fn catch_coverage(
    facts: &CatchCoverageMap,
    catch: Span,
    effect: &ResolvedType,
) -> CatchCoverage {
    facts
        .get(&catch)
        .and_then(|effects| effects.get(effect))
        .copied()
        .unwrap_or(CatchCoverage::None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckedEffectClass {
    Required,
    AmbientIo,
    TestAssertion,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckedEffectProfile {
    pub required: Vec<ResolvedType>,
    pub ambient: Vec<ResolvedType>,
    pub test_assertion: Vec<ResolvedType>,
}

impl CheckedEffectProfile {
    pub fn classify(effects: impl IntoIterator<Item = ResolvedType>) -> Self {
        let mut profile = Self::default();
        for effect in effects {
            let target = match classify_effect(&effect) {
                CheckedEffectClass::Required => &mut profile.required,
                CheckedEffectClass::AmbientIo => &mut profile.ambient,
                CheckedEffectClass::TestAssertion => &mut profile.test_assertion,
            };
            if !target.contains(&effect) {
                target.push(effect);
            }
        }
        profile
    }
}

pub fn classify_effect(effect: &ResolvedType) -> CheckedEffectClass {
    match effect {
        ResolvedType::Class(class)
            if matches!(
                class.name.as_str(),
                crate::compiler_known_io::IO_ERROR | crate::compiler_known_io::INVALID_UTF8_ERROR
            ) =>
        {
            CheckedEffectClass::AmbientIo
        }
        ResolvedType::Class(class) if class.name == crate::compiler_known_test::ASSERTION_ERROR => {
            CheckedEffectClass::TestAssertion
        }
        _ => CheckedEffectClass::Required,
    }
}

pub fn is_ambient_io_effect(effect: &ResolvedType) -> bool {
    classify_effect(effect) == CheckedEffectClass::AmbientIo
}

pub fn is_test_assertion_effect(effect: &ResolvedType) -> bool {
    classify_effect(effect) == CheckedEffectClass::TestAssertion
}

pub fn is_automatic_effect(effect: &ResolvedType) -> bool {
    matches!(
        classify_effect(effect),
        CheckedEffectClass::AmbientIo | CheckedEffectClass::TestAssertion
    )
}

pub(crate) fn record_effect_site(
    sites: &mut EffectSiteMap,
    span: Span,
    effects: impl IntoIterator<Item = ResolvedType>,
) {
    let site = sites.entry(span).or_default();
    for effect in effects {
        if !site.contains(&effect) {
            site.push(effect);
        }
    }
}

pub(crate) fn effects_at(sites: &EffectSiteMap, span: Span) -> &[ResolvedType] {
    sites.get(&span).map(Vec::as_slice).unwrap_or_default()
}
