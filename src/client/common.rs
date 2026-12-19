//! API shapes shared by Radarr and Sonarr.
//!
//! Only the fields the service actually reads are modelled — everything
//! else is silently ignored by serde. We deliberately do **not** use
//! `deny_unknown_fields` here: the arr APIs add fields between minor
//! versions and we should not crash on that.

use serde::{Deserialize, Serialize};

use super::error::ArrError;
use super::http::HttpCore;

/// A Radarr/Sonarr quality profile. Used when selecting which profile
/// to assign on `addMovie` / `addSeries`.
#[derive(Debug, Clone, Deserialize)]
pub struct QualityProfile {
    pub id: u32,
    pub name: String,
}

/// An arr tag: the id records carry, and the label people see.
#[derive(Debug, Clone, Deserialize)]
pub struct Tag {
    pub id: u32,
    pub label: String,
}

#[derive(Serialize)]
struct NewTag<'a> {
    label: &'a str,
}

/// The ids of `labels` on this arr, creating each label it lacks. Arr
/// tag labels are lowercase and unique, so a label is matched
/// case-insensitively.
///
/// # Errors
///
/// Returns `ArrError` on network, HTTP, or deserialization failure.
pub(super) async fn resolve_tag_ids(
    http: &HttpCore,
    labels: &[String],
) -> Result<Vec<u32>, ArrError> {
    if labels.is_empty() {
        return Ok(Vec::new());
    }
    let existing: Vec<Tag> = http.get_json(PATH_TAG).await?;
    let mut ids = Vec::with_capacity(labels.len());
    for label in labels {
        let id = if let Some(tag) = existing
            .iter()
            .find(|t| t.label.eq_ignore_ascii_case(label))
        {
            tag.id
        } else {
            let created: Tag = http.post_json(PATH_TAG, &NewTag { label }).await?;
            created.id
        };
        ids.push(id);
    }
    Ok(ids)
}

/// Same endpoint on Radarr and Sonarr v3.
pub(super) const PATH_TAG: &str = "/api/v3/tag";

/// A root folder path configured on an arr instance.
#[derive(Debug, Clone, Deserialize)]
pub struct RootFolder {
    pub path: String,
}

/// A language entry as returned by arr media file metadata. The numeric
/// `id` is the key that ties back to config `radarr_id` / `sonarr_id`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Language {
    pub id: u32,
    pub name: String,
}

/// Custom format attached to a media file.
#[derive(Debug, Clone, Deserialize)]
pub struct CustomFormat {
    pub id: u32,
    pub name: String,
}

/// Quality block present on movie/episode file records.
#[derive(Debug, Clone, Deserialize)]
pub struct MediaQuality {
    pub quality: QualityDetail,
}

#[derive(Debug, Clone, Deserialize)]
pub struct QualityDetail {
    pub id: u32,
    pub name: String,
}

/// Idempotent outcome of an `add_*` call. Both variants are success;
/// `AlreadyExisted` carries the record found by a follow-up
/// lookup-by-external-id after a 409 race loss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddOutcome<T> {
    Created(T),
    AlreadyExisted(T),
}

impl<T> AddOutcome<T> {
    pub fn record(&self) -> &T {
        match self {
            Self::Created(r) | Self::AlreadyExisted(r) => r,
        }
    }

    pub fn into_record(self) -> T {
        match self {
            Self::Created(r) | Self::AlreadyExisted(r) => r,
        }
    }
}
