//! Placeholder model constants and provider/model splitting helpers.

use unihistory_core::replay::Model;

/// Placeholder written for a provider or model that a session never named.
pub const UNKNOWN: &str = "<synthetic>";

/// Legacy placeholder marker skipped by parsers to preserve digests from older exports.
pub const LEGACY_PLACEHOLDER: &str = "baton";

/// Splits `model` into `(provider, id)`, substituting [`UNKNOWN`] for missing values.
#[must_use]
pub fn provider_and_id(model: Option<Model<'_>>) -> (&str, &str) {
    let (provider, id) = model.map_or((None, UNKNOWN), |model| model.split());

    (provider.unwrap_or(UNKNOWN), id)
}
