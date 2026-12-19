//! The guided first-run: welcome, services, paths, tracker, done — one
//! step at a time, on top of the same handlers the full Settings page uses.
//!
//! Not a separate configuration path: every step here submits to the very
//! same `/settings/*` handlers [`super::settings`] exposes, with `?next=`
//! appended to the form's `action` so a successful save lands back on the
//! wizard step instead of on the full Settings page (see
//! [`super::settings::NextQuery`]). A validation failure still renders the
//! ordinary Settings page — [`super::settings::reject`] has no notion of the
//! wizard — which is a real seam in the guided flow, but a page that
//! explains what went wrong beats one that cannot show the error at all.
//!
//! Nothing here is itself a source of truth. `sanitize_next` in `settings.rs`
//! is what actually keeps a step's forms from becoming an open redirect;
//! this module only ever builds the `next=` values it hands back to itself.

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use sharerr_core::MediaSource;

use super::WebState;
use super::settings::{arr_section, path_rows, qbit_fields, secrets_present, tracker_fields};
use super::templates::{WizardPage, WizardStep, render};

#[derive(Debug, Default, Deserialize)]
pub struct WizardQuery {
    saved: Option<String>,
}

/// `/wizard` and `/wizard/{step}`: the welcome page when no step is named,
/// and a 404 for a step that does not exist.
pub async fn show(
    State(state): State<WebState>,
    step: Result<Path<WizardStep>, PathRejection>,
    Query(q): Query<WizardQuery>,
) -> Response {
    let step = match step {
        Ok(Path(step)) => step,
        Err(PathRejection::MissingPathParams(_)) => WizardStep::Welcome,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    render(&page(&state, step, q.saved).await)
}

/// Gathers the same handful of fields regardless of which step is showing —
/// cheap enough (one config read, one vault-key-names read, no network) that
/// there is nothing to gain from fetching only what one step needs.
async fn page(state: &WebState, step: WizardStep, saved: Option<String>) -> WizardPage {
    let config = state.serve.config().await;
    let secrets = secrets_present(config.vault_path()).await;
    let is_set = |key: &str| secrets.contains(key);
    let locks = super::config_io::env_overrides();

    // Sonarr and Radarr only, same primary/secondary split Settings draws —
    // the rest stay behind that page's disclosure rather than crowding a
    // first-run step meant to take a minute.
    let arrs = [MediaSource::Sonarr, MediaSource::Radarr]
        .into_iter()
        .filter_map(|kind| arr_section(kind, &config, &is_set, true))
        .collect::<Vec<_>>();

    let path_map = path_rows(&config);

    WizardPage {
        signed_in: true,
        step,
        saved,
        master_key_present: sharerr_store::master_key_from_env().is_ok(),
        locks,

        tag: config.tag.clone(),
        arrs,

        qbit: qbit_fields(&config, &is_set),

        path_map,

        tracker: tracker_fields(&config, &is_set),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::web::web_state;
    use axum::http::StatusCode;

    /// Every step must render — this is the whole guard against a template
    /// referencing a field the Rust side stopped populating.
    #[tokio::test]
    async fn every_step_renders_on_an_unconfigured_instance() {
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve);

        for step in [
            WizardStep::Welcome,
            WizardStep::Services,
            WizardStep::Paths,
            WizardStep::Tracker,
            WizardStep::Done,
        ] {
            let response = render(&page(&state, step, None).await);
            assert_eq!(response.status(), StatusCode::OK, "{step:?}");
        }
    }

    #[tokio::test]
    async fn only_sonarr_and_radarr_appear_in_the_services_step() {
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve);

        let wizard = page(&state, WizardStep::Services, None).await;
        let sources: Vec<_> = wizard.arrs.iter().map(|a| a.source).collect();
        assert_eq!(sources, vec!["sonarr", "radarr"]);
    }

    /// The handler renders every step the path can name, forwarding its
    /// query; a path naming no step is a 404.
    #[tokio::test]
    async fn the_handler_renders_every_named_step() {
        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let state = web_state(serve);
        let saved = || {
            Query(WizardQuery {
                saved: Some("tracker".to_owned()),
            })
        };

        for step in [
            WizardStep::Welcome,
            WizardStep::Services,
            WizardStep::Paths,
            WizardStep::Tracker,
            WizardStep::Done,
        ] {
            let response = show(State(state.clone()), Ok(Path(step)), saved()).await;
            assert_eq!(response.status(), StatusCode::OK, "{step:?}");
        }
    }

    #[tokio::test]
    async fn an_unknown_step_is_not_found() {
        use tower::ServiceExt as _;

        let (_dir, serve) = crate::state::fixtures::unconfigured();
        let app = axum::Router::new()
            .route("/wizard/{step}", axum::routing::get(show))
            .with_state(web_state(serve));
        let request = axum::http::Request::get("/wizard/nope")
            .body(axum::body::Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// A configured qBittorrent-side path must round-trip into the rendered
    /// row rather than silently falling back to the `unwrap_or_default` empty
    /// string the way an unmapped row does.
    #[tokio::test]
    async fn a_path_mapping_with_a_qbit_side_renders_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = sharerr_core::Config {
            data_dir: dir.path().to_path_buf(),
            path_map: vec![sharerr_core::config::PathMapping {
                arr: "/data/tv".into(),
                sharerr: "/share/tv".into(),
                qbit: Some("/downloads/tv".into()),
            }],
            ..sharerr_core::Config::default()
        };
        let path = dir.path().join("sharerr.toml");
        let serve = std::sync::Arc::new(crate::state::ServeState::new(config, path, None));
        let state = web_state(serve);

        let wizard = page(&state, WizardStep::Paths, None).await;
        let row = wizard
            .path_map
            .iter()
            .find(|r| r.arr == "/data/tv")
            .expect("the configured mapping must appear");
        assert_eq!(row.qbit, "/downloads/tv");

        // The trailing blank row for adding a new mapping is still appended.
        assert!(wizard.path_map.iter().any(|r| r.arr.is_empty()));
    }
}
