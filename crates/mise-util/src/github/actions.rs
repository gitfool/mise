//! GitHub Actions workflow runs and their artifacts, for tools that publish
//! builds as workflow artifacts instead of release assets.

use super::{cache_dir, get_headers};
use crate::cache::{CacheManager, CacheManagerBuilder};
use eyre::{Result, bail};
use futures_util::future::try_join_all;
use heck::ToKebabCase;
use mise_settings::Settings;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock as Lazy;
use tokio::sync::RwLock;

/// The newest runs of a workflow that are read for versions: one page, the
/// longest GitHub serves. It is read unfiltered and filtered here, because
/// GitHub's `branch`, `event` and `status` filters go through a search that
/// sometimes returns a stale, partial list.
const RUNS_PER_PAGE: u32 = 100;

/// The successful runs whose artifact names are read, one request each, when
/// the tool sets no `workflow_runs`.
pub const DEFAULT_ARTIFACT_RUNS: u32 = 20;

/// The most successful runs whose artifact names are read.
pub const MAX_ARTIFACT_RUNS: u32 = RUNS_PER_PAGE;

/// Artifacts read from one run. A run with more is read up to this many.
const ARTIFACTS_PER_PAGE: u32 = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRun {
    pub id: u64,
    pub run_number: u64,
    pub head_branch: Option<String>,
    pub head_sha: String,
    pub event: String,
    pub conclusion: Option<String>,
    pub created_at: String,
    pub html_url: String,
    pub repository: RunRepository,
    pub head_repository: Option<RunRepository>,
    #[serde(default)]
    pub head_commit: Option<HeadCommit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRepository {
    pub id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeadCommit {
    /// The commit's committer date, as RFC 3339.
    #[serde(default)]
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowArtifact {
    pub id: u64,
    pub name: String,
    pub size_in_bytes: u64,
    pub archive_download_url: String,
    pub expired: bool,
    #[serde(default)]
    pub expires_at: Option<String>,
    /// `sha256:<hex>` of the download, for artifacts uploaded since GitHub
    /// started recording it.
    #[serde(default)]
    pub digest: Option<String>,
}

/// A successful run of a workflow. `artifact_names` are the names of its
/// artifacts, read only when versions are named after them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactBuild {
    pub run: WorkflowRun,
    pub artifact_names: Option<Vec<String>>,
}
#[derive(Deserialize)]
struct RunsPage {
    workflow_runs: Vec<WorkflowRun>,
}

#[derive(Deserialize)]
struct ArtifactsPage {
    artifacts: Vec<WorkflowArtifact>,
}

#[derive(Deserialize)]
struct RepositoryDefaults {
    default_branch: String,
}

impl WorkflowRun {
    /// Whether this run is a successful build of a push to `branch` of the
    /// repository itself. A pull request from a fork runs with the fork's
    /// branch, which can be named like `branch`, and uploads its artifacts
    /// into this repository, so the event and the head repository both count.
    pub fn built(&self, branch: &str) -> bool {
        self.event == "push"
            && self.conclusion.as_deref() == Some("success")
            && self.head_branch.as_deref() == Some(branch)
            && self
                .head_repository
                .as_ref()
                .is_some_and(|head| head.id == self.repository.id)
    }
}

static BUILDS_CACHE: Lazy<RwLock<HashMap<String, CacheManager<Vec<ArtifactBuild>>>>> =
    Lazy::new(Default::default);

/// The successful push runs of `workflow` on `branch` among its newest runs,
/// newest first. `branch` defaults to the repository's default branch. With
/// `artifact_runs`, only that many of them are kept, with their artifact
/// names, and a run without artifacts is left out. Cached like a release
/// listing: the runs page is one request, and the names of a run's artifacts
/// cost one the first time that run is read.
pub async fn list_artifact_builds(
    api_url: &str,
    repo: &str,
    workflow: &str,
    branch: Option<&str>,
    artifact_runs: Option<u32>,
) -> Result<Vec<ArtifactBuild>> {
    if workflow.is_empty() || workflow.contains(['/', '?', '#', '%']) {
        bail!(
            "invalid workflow {workflow:?}: expected a workflow file name, such as build.yml, or a workflow id"
        );
    }
    let key = format!(
        "{}-actions-{}",
        repo.to_kebab_case(),
        crate::hash::hash_to_str(&(api_url, repo, workflow, branch, artifact_runs))
    );
    BUILDS_CACHE
        .write()
        .await
        .entry(key.clone())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    let caches = BUILDS_CACHE.read().await;
    let cache = caches.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || {
            fetch_artifact_builds(api_url, repo, workflow, branch, artifact_runs).await
        })
        .await?
        .clone())
}

async fn fetch_artifact_builds(
    api_url: &str,
    repo: &str,
    workflow: &str,
    branch: Option<&str>,
    artifact_runs: Option<u32>,
) -> Result<Vec<ArtifactBuild>> {
    let branch = match branch {
        Some(branch) => branch.to_string(),
        None => default_branch(api_url, repo).await?,
    };
    let url = format!(
        "{api_url}/repos/{repo}/actions/workflows/{workflow}/runs?per_page={RUNS_PER_PAGE}"
    );
    let headers = get_headers(&url, api_url)?;
    let page: RunsPage = crate::http::HTTP_FETCH
        .json_with_headers(url, &headers)
        .await?;
    let runs = page
        .workflow_runs
        .into_iter()
        .filter(|run| run.built(&branch));
    let Some(artifact_runs) = artifact_runs else {
        return Ok(runs
            .map(|run| ArtifactBuild {
                run,
                artifact_names: None,
            })
            .collect());
    };
    let builds = try_join_all(runs.take(artifact_runs as usize).map(|run| async move {
        let names = run_artifact_names(api_url, repo, run.id).await?;
        Ok::<_, eyre::Report>(ArtifactBuild {
            run,
            artifact_names: Some(names),
        })
    }))
    .await?;
    Ok(builds
        .into_iter()
        .filter(|build| build.artifact_names.as_ref().is_some_and(|n| !n.is_empty()))
        .collect())
}

/// Where a run's cached data lives. Keyed by the API too, as a run id is only
/// unique on one host.
fn run_cache_path(api_url: &str, repo: &str, run_id: u64, what: &str) -> std::path::PathBuf {
    cache_dir().join(format!(
        "{}-run-{run_id}-{what}-{}.msgpack.z",
        repo.to_kebab_case(),
        crate::hash::hash_to_str(&(api_url, repo))
    ))
}

/// The names of the run's artifacts. A run's artifacts keep their names, even
/// when they expire or a re-run uploads them again, so the names are cached
/// for good and read once per run.
async fn run_artifact_names(api_url: &str, repo: &str, run_id: u64) -> Result<Vec<String>> {
    let cache: CacheManager<Vec<String>> =
        CacheManagerBuilder::new(run_cache_path(api_url, repo, run_id, "artifact-names")).build();
    Ok(cache
        .get_or_try_init_async(async || {
            let artifacts = list_run_artifacts(api_url, repo, run_id).await?;
            Ok(artifacts
                .into_iter()
                .map(|artifact| artifact.name)
                .collect())
        })
        .await?
        .clone())
}

/// The artifacts of the run `run_id` that have not expired. Cached like a
/// release listing, so `mise lock` reads them once for every platform.
pub async fn list_run_artifacts(
    api_url: &str,
    repo: &str,
    run_id: u64,
) -> Result<Vec<WorkflowArtifact>> {
    let cache: CacheManager<Vec<WorkflowArtifact>> =
        CacheManagerBuilder::new(run_cache_path(api_url, repo, run_id, "artifacts"))
            .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
            .build();
    Ok(cache
        .get_or_try_init_async(async || {
            let url = format!(
                "{api_url}/repos/{repo}/actions/runs/{run_id}/artifacts?per_page={ARTIFACTS_PER_PAGE}"
            );
            let headers = get_headers(&url, api_url)?;
            let page: ArtifactsPage = crate::http::HTTP_FETCH
                .json_with_headers(url, &headers)
                .await?;
            Ok(page
                .artifacts
                .into_iter()
                .filter(|artifact| !artifact.expired)
                .collect())
        })
        .await?
        .clone())
}

/// The artifact `artifact_id`, read fresh: an install pinned to it by a
/// lockfile needs to know whether it still exists and has not expired.
pub async fn get_artifact(api_url: &str, repo: &str, artifact_id: u64) -> Result<WorkflowArtifact> {
    let url = format!("{api_url}/repos/{repo}/actions/artifacts/{artifact_id}");
    let headers = get_headers(&url, api_url)?;
    crate::http::HTTP_FETCH
        .json_with_headers(url, &headers)
        .await
}
async fn default_branch(api_url: &str, repo: &str) -> Result<String> {
    let url = format!("{api_url}/repos/{repo}");
    let headers = get_headers(&url, api_url)?;
    let repository: RepositoryDefaults = crate::http::HTTP_FETCH
        .json_with_headers(url, &headers)
        .await?;
    Ok(repository.default_branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(event: &str, conclusion: &str, branch: &str, head_repository: u64) -> WorkflowRun {
        WorkflowRun {
            id: 1,
            run_number: 1,
            head_branch: Some(branch.into()),
            head_sha: "0123456789abcdef".into(),
            event: event.into(),
            conclusion: Some(conclusion.into()),
            created_at: "2026-01-01T00:00:00Z".into(),
            html_url: "https://github.com/owner/tool/actions/runs/1".into(),
            repository: RunRepository { id: 7 },
            head_repository: Some(RunRepository {
                id: head_repository,
            }),
            head_commit: None,
        }
    }

    #[test]
    fn a_successful_push_to_the_branch_is_a_build() {
        assert!(run("push", "success", "main", 7).built("main"));
    }

    #[test]
    fn other_runs_are_not_builds() {
        assert!(!run("push", "success", "other", 7).built("main"));
        assert!(!run("push", "failure", "main", 7).built("main"));
        assert!(!run("workflow_dispatch", "success", "main", 7).built("main"));
        assert!(!run("pull_request", "success", "main", 8).built("main"));
        assert!(!run("push", "success", "main", 8).built("main"));
    }
}
