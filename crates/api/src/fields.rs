//! Request and response pieces the monitoring configuration routes share: labels, pages and
//! cursors.

use std::collections::BTreeMap;

use serde::Deserialize;
use stonefly_application::ports::{Page, PageRequest};
use stonefly_domain::monitoring::{LabelSelector, Labels};
use stonefly_domain::{ValidationError, ValidationErrors, Validator};
use utoipa::IntoParams;
use uuid::Uuid;

pub(crate) const DEFAULT_LIMIT: u32 = 50;
pub(crate) const MAX_LIMIT: u32 = 200;

pub(crate) fn labels_from(raw: BTreeMap<String, String>) -> Result<Labels, ValidationError> {
    Labels::parse(raw)
}

pub(crate) fn labels_to(labels: &Labels) -> BTreeMap<String, String> {
    labels
        .iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// A selector sent as an object of label keys to values that must all match (`{}` matches
/// every channel), checked by the rules labels follow. Errors name `selector`.
pub(crate) fn selector_from(
    raw: BTreeMap<String, String>,
) -> Result<LabelSelector, ValidationError> {
    Labels::parse(raw)
        .map(LabelSelector::from)
        .map_err(|error| ValidationError::new("selector", error.reason))
}

pub(crate) fn selector_to(selector: &LabelSelector) -> BTreeMap<String, String> {
    selector
        .terms()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// `?limit=...&cursor=...` of a list without filters.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct PageParams {
    /// Page size, 1 to 200. Default 50.
    pub(crate) limit: Option<u32>,
    /// The `next_cursor` of the previous page.
    pub(crate) cursor: Option<String>,
}

impl PageParams {
    pub(crate) fn page(&self) -> Result<PageRequest, ValidationErrors> {
        let mut v = Validator::default();
        let page = page_request(&mut v, self.limit, self.cursor.as_deref());
        v.finish(|| page)
    }
}

/// The page size and cursor of a list request, checked.
pub(crate) fn page_request(
    v: &mut Validator,
    limit: Option<u32>,
    cursor: Option<&str>,
) -> Option<PageRequest> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    let limit = v.check(if (1..=MAX_LIMIT).contains(&limit) {
        Ok(limit)
    } else {
        Err(ValidationError::new(
            "limit",
            format!("must be 1 to {MAX_LIMIT}"),
        ))
    });
    let after = v.check(match cursor {
        None => Ok(None),
        Some(raw) => Uuid::try_parse(raw).map(Some).map_err(|_| {
            ValidationError::new(
                "cursor",
                "is not a cursor this API issued; pass the next_cursor of the previous page",
            )
        }),
    });
    Some(PageRequest {
        after: after?,
        limit: limit?,
    })
}

/// The cursor to hand out for the next page. Opaque to clients: today the last id seen.
pub(crate) fn next_cursor<T>(page: &Page<T>) -> Option<String> {
    page.next_after.map(|id| id.simple().to_string())
}

/// `?labels=...&limit=...&cursor=...`, checked together so every bad value is reported.
pub(crate) fn selector_and_page(
    labels: Option<&str>,
    limit: Option<u32>,
    cursor: Option<&str>,
) -> Result<(LabelSelector, PageRequest), ValidationErrors> {
    let mut v = Validator::default();
    let selector = v.check(LabelSelector::parse(labels.unwrap_or_default()));
    let page = page_request(&mut v, limit, cursor);
    v.finish(|| Some((selector?, page?)))
}

/// The version a delete applies to.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct VersionParam {
    /// The version you read. The delete happens only while it is still current; otherwise the
    /// answer is 409 `version_conflict`.
    pub(crate) version: i64,
}

/// Distinguishes a field sent as `null` from a field left out: `Some(None)` and `None`.
pub(crate) fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}
