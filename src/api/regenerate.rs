//! Regeneration HTTP adapter — thin wrapper around [`crate::reconcile`].

use axum::extract::{Query, State};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;
use utoipa::IntoParams;

use super::error::ApiError;
use super::state::ApiState;
use crate::client::{ArrClient, ArrError, Tag};
use crate::config::InstanceConfig;
use crate::link::LinkManager;
use crate::reconcile::{self, RegenerateResult, TitleTags};

#[derive(Debug, Deserialize, IntoParams)]
pub struct RegenerateQuery {
    /// When true, report what would be done without creating links
    #[serde(default)]
    pub dry_run: bool,
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/regenerate",
    tag = "admin",
    params(RegenerateQuery),
    responses(
        (status = 200, description = "Regeneration result", body = RegenerateResult),
        (status = 400, description = "No instances configured or ffprobe unavailable"),
        (status = 500, description = "An instance's title tags could not be read"),
    ),
    security(("api_key" = []))
)]
/// `POST /admin/regenerate?dry_run=true|false`
pub async fn trigger(
    State(state): State<ApiState>,
    Query(query): Query<RegenerateQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let detector = state
        .detector
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("ffprobe not available on this host".to_owned()))?;

    let config = state.config.as_ref().ok_or_else(|| {
        ApiError::BadRequest("no config loaded — complete setup first".to_owned())
    })?;
    if config.instances.is_empty() {
        return Err(ApiError::BadRequest(
            "no instances configured — add at least one via POST /api/v1/instances".to_owned(),
        ));
    }
    let instances = &config.instances;

    let link_managers: Vec<(String, LinkManager)> = instances
        .iter()
        .map(|i| (i.name.clone(), LinkManager::from_instance(i)))
        .collect();

    // Without the tags the walk would route every title to its default
    // root and pull routed titles out of their library, so no tags, no walk.
    let tags = fetch_title_tags(instances)
        .await
        .map_err(|e| ApiError::Internal(format!("cannot read title tags, nothing changed: {e}")))?;

    let result = reconcile::regenerate_all(
        instances,
        detector,
        &link_managers,
        &tags,
        &config.languages.primary,
        query.dry_run,
    )
    .await;
    Ok(Json(result))
}

/// A title's path in the arr and its tag ids.
type TaggedPath = (Option<String>, Vec<u32>);

/// Every title's tag labels, keyed by its folder name in the instance's
/// storage. A file is routed by its owner's tags into every library it
/// serves, so once any instance has a route, every instance is asked.
async fn fetch_title_tags(instances: &[InstanceConfig]) -> Result<TitleTags, ArrError> {
    let mut tags = TitleTags::default();
    if instances.iter().all(|i| i.library_routes.is_empty()) {
        return Ok(tags);
    }
    for instance in instances {
        let (known, titles): (Vec<Tag>, Vec<TaggedPath>) = match ArrClient::from_instance(instance)?
        {
            ArrClient::Radarr(c) => (
                c.tags().await?,
                c.list_movies()
                    .await?
                    .into_iter()
                    .map(|m| (m.path, m.tags))
                    .collect(),
            ),
            ArrClient::Sonarr(c) => (
                c.tags().await?,
                c.list_series()
                    .await?
                    .into_iter()
                    .map(|s| (s.path, s.tags))
                    .collect(),
            ),
        };
        for (path, ids) in titles {
            let Some(folder) = path.as_deref().and_then(folder_name) else {
                continue;
            };
            tags.insert(&instance.name, folder, tag_labels(&known, &ids));
        }
    }
    Ok(tags)
}

/// The last component of an arr path. Arr paths are POSIX, whatever
/// host this runs on.
fn folder_name(path: &str) -> Option<&str> {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
}

fn tag_labels(known: &[Tag], ids: &[u32]) -> Vec<String> {
    ids.iter()
        .filter_map(|id| known.iter().find(|t| t.id == *id))
        .map(|t| t.label.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[test]
    fn folder_name_is_the_last_component() {
        assert_eq!(
            folder_name("/data/storage/radarr-fr/Cars (2006)"),
            Some("Cars (2006)")
        );
        assert_eq!(folder_name("/tv/Bluey (2018)/"), Some("Bluey (2018)"));
        assert_eq!(folder_name("/"), None);
    }

    #[test]
    fn tag_labels_maps_ids_and_drops_unknown_ones() {
        let known = vec![
            Tag {
                id: 1,
                label: "kids".to_owned(),
            },
            Tag {
                id: 2,
                label: "4k".to_owned(),
            },
        ];
        assert_eq!(tag_labels(&known, &[2, 9, 1]), vec!["4k", "kids"]);
    }

    fn instance(
        name: &str,
        kind: crate::config::InstanceKind,
        url: String,
        routed: bool,
    ) -> InstanceConfig {
        InstanceConfig {
            name: name.to_owned(),
            kind,
            language: "fr".to_owned(),
            url,
            api_key: "k".to_owned(),
            storage_path: "/storage".into(),
            library_path: "/library".into(),
            library_routes: if routed {
                vec![crate::config::LibraryRoute {
                    tag: "kids".to_owned(),
                    library_path: "/kids".into(),
                    propagate_add: true,
                }]
            } else {
                vec![]
            },
            link_strategy: crate::config::LinkStrategy::Symlink,
            propagate_delete: true,
        }
    }

    async fn mount(server: &MockServer, api: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(api))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn fetch_title_tags_reads_every_instance_once_one_has_a_route() {
        use crate::config::InstanceKind;
        let radarr = MockServer::start().await;
        mount(
            &radarr,
            "/api/v3/tag",
            json!([{ "id": 1, "label": "kids" }]),
        )
        .await;
        mount(
            &radarr,
            "/api/v3/movie",
            json!([
                { "id": 1, "title": "Cars", "year": 2006, "tmdbId": 920, "qualityProfileId": 1,
                  "hasFile": true, "path": "/data/storage/radarr-fr/Cars (2006)", "tags": [1] },
                { "id": 2, "title": "Heat", "year": 1995, "tmdbId": 949, "qualityProfileId": 1,
                  "hasFile": true, "path": "/data/storage/radarr-fr/Heat (1995)" }
            ]),
        )
        .await;
        // Route-less, yet still read: its files feed the routed library.
        let sonarr = MockServer::start().await;
        mount(
            &sonarr,
            "/api/v3/tag",
            json!([{ "id": 4, "label": "kids" }]),
        )
        .await;
        mount(
            &sonarr,
            "/api/v3/series",
            json!([{ "id": 3, "title": "Bluey", "tvdbId": 353_546, "qualityProfileId": 1,
                     "seasonFolder": true, "monitored": true,
                     "path": "/data/storage/sonarr-en/Bluey (2018)", "tags": [4] }]),
        )
        .await;
        let instances = [
            instance("radarr-fr", InstanceKind::Radarr, radarr.uri(), true),
            instance("sonarr-en", InstanceKind::Sonarr, sonarr.uri(), false),
        ];

        let tags = fetch_title_tags(&instances).await.unwrap();

        assert_eq!(tags.get("radarr-fr", "Cars (2006)"), ["kids"]);
        assert_eq!(tags.get("radarr-fr", "Heat (1995)"), [] as [String; 0]);
        assert_eq!(tags.get("sonarr-en", "Bluey (2018)"), ["kids"]);
    }

    #[tokio::test]
    async fn fetch_title_tags_fails_when_an_arr_cannot_be_read() {
        let radarr = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&radarr)
            .await;
        let instances = [instance(
            "radarr-fr",
            crate::config::InstanceKind::Radarr,
            radarr.uri(),
            true,
        )];
        assert!(fetch_title_tags(&instances).await.is_err());
    }

    #[tokio::test]
    async fn fetch_title_tags_asks_nothing_without_routes() {
        let instances = [instance(
            "radarr-fr",
            crate::config::InstanceKind::Radarr,
            "http://127.0.0.1:9".to_owned(),
            false,
        )];
        let tags = fetch_title_tags(&instances).await.unwrap();
        assert_eq!(tags.get("radarr-fr", "x"), [] as [String; 0]);
    }
}
