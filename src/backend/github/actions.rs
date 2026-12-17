//! A `github:` tool with a `workflow`: each successful run of the workflow is
//! a version, installed from the run's artifacts instead of a release.

use crate::backend::VersionInfo;
use crate::file::{self, ExtractionFormat};
use crate::github::actions::ArtifactBuild;
use eyre::{Result, WrapErr, bail, eyre};
use regex::Regex;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Characters of the head commit `short_sha` keeps.
const SHORT_SHA_LEN: usize = 7;

/// A run's version when neither `derived_version` nor `artifact_version_regex`
/// is set: the commit date as `yyMM.dHH.mss`, such as `2612.1218.5258` for a
/// commit at 2026-12-12T18:52:58Z.
const DEFAULT_TEMPLATE: &str = r#"{{ commit_date | date(format="%y%m.%-d%H.%-M%S") }}"#;

/// How a run's version is named: `artifact_version_regex` reads a version
/// from the run's artifact names, and `derived_version` renders the version
/// from the run, with that match as `matched_version`.
#[derive(Debug)]
pub(super) struct ArtifactVersioning {
    regex: Option<Regex>,
    template: Option<String>,
}

impl ArtifactVersioning {
    pub(super) fn new(regex: Option<&str>, template: Option<&str>) -> Result<Self> {
        let regex = regex
            .map(|pattern| {
                Regex::new(pattern)
                    .map_err(|e| eyre!("invalid artifact_version_regex {pattern:?}: {e}"))
            })
            .transpose()?;
        Ok(Self {
            regex,
            template: template.map(str::to_string),
        })
    }

    /// Whether versions are named after artifact names, which the listing
    /// then reads for each run.
    pub(super) fn reads_artifacts(&self) -> bool {
        self.regex.is_some()
    }

    /// Whether versions are named after the commit date, which need not
    /// follow the order the commits were pushed and built in.
    fn reads_commit_date(&self) -> bool {
        match (&self.template, &self.regex) {
            (Some(template), _) => template.contains("commit_date"),
            (None, regex) => regex.is_none(),
        }
    }

    /// The version `build` is listed as. `None` when `artifact_version_regex`
    /// is set and no artifact name matches it.
    pub(super) fn version_of(&self, build: &ArtifactBuild) -> Result<Option<String>> {
        let matched = match &self.regex {
            Some(regex) => match matched_version(regex, build)? {
                Some(matched) => Some(matched),
                None => return Ok(None),
            },
            None => None,
        };
        match (&self.template, matched) {
            (None, Some(matched)) => Ok(Some(matched)),
            (template, matched) => render_version(
                template.as_deref().unwrap_or(DEFAULT_TEMPLATE),
                build,
                matched.as_deref(),
            )
            .map(Some),
        }
    }
}

/// The version every artifact of `build` that matches `regex` names: its first
/// capture group, or the whole match without one, as the http backend's
/// `version_regex` reads a version. Every artifact that matches must name the
/// same version, or the regex is too loose to tell which build is which.
fn matched_version(regex: &Regex, build: &ArtifactBuild) -> Result<Option<String>> {
    let mut named: BTreeMap<&str, &str> = BTreeMap::new();
    for name in build.artifact_names.iter().flatten() {
        let Some(captures) = regex.captures(name) else {
            continue;
        };
        let Some(version) = captures.get(1).or_else(|| captures.get(0)) else {
            continue;
        };
        named.entry(version.as_str()).or_insert(name);
    }
    if named.len() > 1 {
        let found = named
            .iter()
            .map(|(version, name)| format!("{version} from {name}"))
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "artifact_version_regex names more than one version in run {} ({}): {found}. \
             Make it match one version per run",
            build.run.run_number,
            build.run.html_url
        );
    }
    Ok(named.into_keys().next().map(str::to_string))
}

fn render_version(template: &str, build: &ArtifactBuild, matched: Option<&str>) -> Result<String> {
    let run = &build.run;
    let mut ctx = crate::tera::BASE_CONTEXT.clone();
    ctx.insert("run_number", &run.run_number);
    ctx.insert("run_id", &run.id);
    ctx.insert("sha", &run.head_sha);
    ctx.insert(
        "short_sha",
        &run.head_sha[..run.head_sha.len().min(SHORT_SHA_LEN)],
    );
    ctx.insert("run_date", &run.created_at);
    if let Some(date) = run
        .head_commit
        .as_ref()
        .and_then(|c| c.timestamp.as_deref())
    {
        ctx.insert("commit_date", date);
    }
    if let Some(matched) = matched {
        ctx.insert("matched_version", matched);
    }
    let mut tera = crate::tera::get_tera(None);
    let version = crate::tera::render_str(&mut tera, template, &ctx).map_err(|e| {
        eyre!(
            "derived_version {template:?} failed for run {} ({}): {e}",
            run.run_number,
            run.html_url
        )
    })?;
    let version = version.trim();
    if version.is_empty() {
        bail!(
            "derived_version {template:?} is empty for run {} ({})",
            run.run_number,
            run.html_url
        );
    }
    Ok(version.to_string())
}

/// `builds` with their versions, newest run first. When several runs name the
/// same version, the newest run is that version.
fn named_builds<'a>(
    builds: &'a [ArtifactBuild],
    versioning: &ArtifactVersioning,
) -> Result<Vec<(String, &'a ArtifactBuild)>> {
    let mut builds: Vec<&ArtifactBuild> = builds.iter().collect();
    builds.sort_by_key(|build| std::cmp::Reverse(build.run.run_number));
    let mut named: Vec<(String, &ArtifactBuild)> = Vec::new();
    for build in builds {
        let Some(version) = versioning.version_of(build)? else {
            continue;
        };
        if named.iter().all(|(listed, _)| *listed != version) {
            named.push((version, build));
        }
    }
    Ok(named)
}

/// The newer runs among `named` (newest first) whose commit is dated before the
/// commit of the run listed before them, with that run: a commit pushed after
/// a newer one, or a branch reset to an older commit. Their commit-date
/// versions read older than the versions before them.
fn commit_date_regressions<'a>(
    named: &[(String, &'a ArtifactBuild)],
) -> Vec<(&'a ArtifactBuild, &'a ArtifactBuild)> {
    let commit_date = |build: &ArtifactBuild| {
        build
            .run
            .head_commit
            .as_ref()
            .and_then(|c| c.timestamp.as_deref())
            .and_then(|date| date.parse::<jiff::Timestamp>().ok())
    };
    named
        .windows(2)
        .filter_map(|pair| {
            let (newer, older) = (pair[0].1, pair[1].1);
            (commit_date(newer)? < commit_date(older)?).then_some((newer, older))
        })
        .collect()
}

/// The versions `builds` list, oldest run first.
pub(super) fn list_versions(
    builds: &[ArtifactBuild],
    versioning: &ArtifactVersioning,
) -> Result<Vec<VersionInfo>> {
    let named = named_builds(builds, versioning)?;
    if versioning.reads_commit_date() {
        for (newer, older) in commit_date_regressions(&named) {
            warn!(
                "run {} ({}) built a commit dated before the commit of run {}, so its \
                 commit_date version reads older though the run is newer; mise orders \
                 versions by run",
                newer.run.run_number, newer.run.html_url, older.run.run_number
            );
        }
    }
    let mut versions: Vec<VersionInfo> = named
        .into_iter()
        .map(|(version, build)| VersionInfo {
            version,
            created_at: Some(build.run.created_at.clone()),
            release_url: Some(build.run.html_url.clone()),
            prerelease: Some(false),
            ..Default::default()
        })
        .collect();
    versions.reverse();
    Ok(versions)
}

/// The run that is `version`.
pub(super) fn find_build<'a>(
    builds: &'a [ArtifactBuild],
    versioning: &ArtifactVersioning,
    version: &str,
) -> Result<Option<&'a ArtifactBuild>> {
    Ok(named_builds(builds, versioning)?
        .into_iter()
        .find(|(named, _)| named == version)
        .map(|(_, build)| build))
}

/// The file to install from a downloaded artifact. An artifact uploaded with
/// `archive: false` is the uploaded file itself. Otherwise GitHub serves a zip
/// of the upload, which mise installs as a zip, or, when `inner` names a file
/// in it or the zip holds a single archive, as that file.
pub(super) fn install_file(download: &Path, inner: Option<&str>) -> Result<PathBuf> {
    let name = download
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    if !is_zip(download)? {
        if let Some(inner) = inner {
            bail!("artifact_file {inner:?} is set, but artifact {name} is not a zip archive");
        }
        return Ok(download.to_path_buf());
    }
    let mut archive = zip::ZipArchive::new(std::fs::File::open(download)?)
        .wrap_err_with(|| format!("failed to read artifact {name}"))?;
    let files: Vec<String> = archive
        .file_names()
        .filter_map(|entry| entry.ok())
        .filter(|entry| !entry.ends_with('/'))
        .map(|entry| entry.into_owned())
        .collect();
    let entry = match inner {
        Some(pattern) => Some(pick_file(&files, pattern).ok_or_else(|| {
            eyre!(
                "no file in artifact {name} matches artifact_file {pattern:?}. Files: {}",
                files.join(", ")
            )
        })?),
        None => match files.as_slice() {
            [only] if ExtractionFormat::from_file_name(only) != ExtractionFormat::Raw => {
                Some(only.clone())
            }
            _ => None,
        },
    };
    let Some(entry) = entry else {
        if ExtractionFormat::from_file_name(&name) == ExtractionFormat::Zip {
            return Ok(download.to_path_buf());
        }
        let zipped = download.with_file_name(format!("{name}.zip"));
        std::fs::rename(download, &zipped)?;
        return Ok(zipped);
    };
    let entry_name = Path::new(&entry)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    if !file::is_plain_file_name(&entry_name) {
        bail!("artifact {name} holds a file with an unusable name: {entry:?}");
    }
    let dir = download.with_file_name(format!("{name}.unzipped"));
    file::remove_all(&dir)?;
    file::create_dir_all(&dir)?;
    let dest = dir.join(&entry_name);
    let mut reader = archive.by_name(&entry)?;
    let mut writer = std::fs::File::create(&dest)?;
    std::io::copy(&mut reader, &mut writer)
        .wrap_err_with(|| format!("failed to unzip {entry} from artifact {name}"))?;
    Ok(dest)
}

/// The id of the artifact a lockfile `url` downloads, when the URL is an
/// artifact download of `repo` on `api_url`. Any other URL is not trusted as
/// one, so the token for `api_url` is never sent elsewhere for it.
pub(super) fn locked_artifact_id(url: &str, api_url: &str, repo: &str) -> Option<u64> {
    let prefix = format!(
        "{}/repos/{repo}/actions/artifacts/",
        api_url.trim_end_matches('/')
    );
    let rest = url.strip_prefix(&prefix)?;
    let id = rest.strip_suffix("/zip")?;
    id.parse().ok()
}

/// The HTTP status a failed download got, wherever in `err`'s chain it is.
/// The download error can reach here as text only, so its message is read
/// too, as `crate::http::error_code` does.
pub(super) fn http_status(err: &eyre::Report) -> Option<u16> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .and_then(reqwest::Error::status)
        .map(|status| status.as_u16())
        .or_else(|| {
            let message = format!("{err:#}");
            [401, 410]
                .into_iter()
                .find(|code| message.contains(&format!("({code} ")))
        })
}

fn is_zip(path: &Path) -> Result<bool> {
    let mut magic = [0u8; 4];
    let mut f = std::fs::File::open(path)?;
    Ok(f.read_exact(&mut magic).is_ok() && magic == *b"PK\x03\x04")
}

/// The file `pattern` names, `*` matching any run of characters and `?` one,
/// matched against the whole path in the zip. The shortest match wins, as for
/// `asset_pattern`.
fn pick_file(files: &[String], pattern: &str) -> Option<String> {
    let regex = Regex::new(&format!(
        "^{}$",
        regex::escape(pattern)
            .replace(r"\*", ".*")
            .replace(r"\?", ".")
    ))
    .ok()?;
    files
        .iter()
        .filter(|f| regex.is_match(f))
        .min_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::actions::{HeadCommit, RunRepository, WorkflowRun};

    fn build(run_number: u64, names: &[&str]) -> ArtifactBuild {
        ArtifactBuild {
            run: WorkflowRun {
                id: run_number * 10,
                run_number,
                head_branch: Some("main".into()),
                head_sha: format!("{run_number:0>4}abcdef0123456789"),
                event: "push".into(),
                conclusion: Some("success".into()),
                created_at: format!("2026-01-{:02}T00:00:00Z", run_number % 28 + 1),
                html_url: format!(
                    "https://github.com/owner/tool/actions/runs/{}",
                    run_number * 10
                ),
                repository: RunRepository { id: 7 },
                head_repository: Some(RunRepository { id: 7 }),
                head_commit: Some(HeadCommit {
                    timestamp: Some(format!("2026-02-03T04:05:{:02}Z", run_number % 60)),
                }),
            },
            artifact_names: Some(names.iter().map(|name| name.to_string()).collect()),
        }
    }

    fn versions(
        builds: Vec<ArtifactBuild>,
        regex: Option<&str>,
        template: Option<&str>,
    ) -> Result<Vec<String>> {
        let versioning = ArtifactVersioning::new(regex, template)?;
        Ok(list_versions(&builds, &versioning)?
            .into_iter()
            .map(|v| v.version)
            .collect())
    }

    #[test]
    fn without_options_a_run_is_named_by_its_commit_date() {
        let builds = vec![
            build(12, &["tool-linux.tar.gz"]),
            build(11, &["tool-linux.tar.gz"]),
        ];
        assert_eq!(
            versions(builds, None, None).unwrap(),
            ["2602.304.511", "2602.304.512"]
        );
    }

    #[test]
    fn without_a_regex_no_artifacts_are_needed() {
        let mut unread = build(12, &[]);
        unread.artifact_names = None;
        assert_eq!(
            versions(vec![unread], None, None).unwrap(),
            ["2602.304.512"]
        );
    }

    #[test]
    fn the_template_reads_the_run() {
        let builds = vec![build(12, &["tool-linux.tar.gz"])];
        let template = "{{ run_number }}-{{ short_sha }}";
        assert_eq!(
            versions(builds, None, Some(template)).unwrap(),
            ["12-0012abc"]
        );
    }

    #[test]
    fn the_regex_names_a_run_by_its_artifacts() {
        let builds = vec![build(
            5,
            &[
                "tool-1.2.0-linux-x64.tar.gz",
                "tool-1.2.0-macos-arm64.zip",
                "tool-docs.zip",
            ],
        )];
        let regex = Some(r"^tool-(?<version>\d+\.\d+\.\d+)-");
        assert_eq!(versions(builds, regex, None).unwrap(), ["1.2.0"]);
    }

    #[test]
    fn the_first_group_names_the_version_without_a_version_group() {
        let builds = vec![build(5, &["tool-1.2.0-linux-x64.tar.gz"])];
        assert_eq!(
            versions(builds, Some(r"^tool-([\d.]+)-"), None).unwrap(),
            ["1.2.0"]
        );
    }

    #[test]
    fn a_regex_that_names_two_versions_in_one_run_fails() {
        let builds = vec![build(
            5,
            &[
                "tool-1.2.0-linux-x64.tar.gz",
                "tool-1.2.0-extras-linux-x64.tar.gz",
            ],
        )];
        let err = versions(builds, Some(r"^tool-(?<version>.+?)-linux-"), None).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("1.2.0 from tool-1.2.0-linux-x64.tar.gz"),
            "{message}"
        );
        assert!(
            message.contains("1.2.0-extras from tool-1.2.0-extras-linux-x64.tar.gz"),
            "{message}"
        );
    }

    #[test]
    fn a_regex_without_a_group_names_the_whole_match() {
        let builds = vec![build(5, &["tool-1.2.0-linux.tar.gz"])];
        assert_eq!(
            versions(builds, Some(r"\d+\.\d+\.\d+"), None).unwrap(),
            ["1.2.0"]
        );
    }

    #[test]
    fn the_first_group_names_the_version() {
        let builds = vec![build(5, &["tool-linux-1.2.0.tar.gz"])];
        let regex = Some(r"^tool-(linux|macos)-(?<version>[\d.]+)\.");
        assert_eq!(versions(builds, regex, None).unwrap(), ["linux"]);
    }

    fn committed(mut build: ArtifactBuild, date: &str) -> ArtifactBuild {
        build.run.head_commit = Some(HeadCommit {
            timestamp: Some(date.into()),
        });
        build
    }

    #[test]
    fn a_newer_run_of_an_older_commit_is_found() {
        let builds = vec![
            committed(build(7, &["tool.zip"]), "2026-02-03T10:00:00Z"),
            committed(build(6, &["tool.zip"]), "2026-02-03T11:00:00Z"),
            committed(build(5, &["tool.zip"]), "2026-02-03T09:00:00Z"),
        ];
        let versioning = ArtifactVersioning::new(None, None).unwrap();
        let named = named_builds(&builds, &versioning).unwrap();
        let found: Vec<_> = commit_date_regressions(&named)
            .into_iter()
            .map(|(newer, older)| (newer.run.run_number, older.run.run_number))
            .collect();
        assert_eq!(found, [(7, 6)]);
    }

    #[test]
    fn a_run_whose_artifacts_name_no_version_is_left_out() {
        let builds = vec![
            build(6, &["tool-docs.zip"]),
            build(5, &["tool-1.2.0-linux.tar.gz"]),
        ];
        assert_eq!(
            versions(builds, Some(r"^tool-(\d[\d.]*)-"), None).unwrap(),
            ["1.2.0"]
        );
    }

    #[test]
    fn the_newest_run_of_a_version_is_that_version() {
        let builds = vec![
            build(7, &["tool-1.3.0-linux.tar.gz"]),
            build(6, &["tool-1.2.0-linux.tar.gz"]),
            build(5, &["tool-1.2.0-linux.tar.gz"]),
        ];
        let versioning = ArtifactVersioning::new(Some(r"^tool-([\d.]+)-"), None).unwrap();
        let listed = list_versions(&builds, &versioning).unwrap();
        let listed: Vec<_> = listed
            .iter()
            .map(|v| (v.version.as_str(), v.release_url.as_deref().unwrap()))
            .collect();
        assert_eq!(
            listed,
            [
                ("1.2.0", "https://github.com/owner/tool/actions/runs/60"),
                ("1.3.0", "https://github.com/owner/tool/actions/runs/70"),
            ]
        );
        let found = find_build(&builds, &versioning, "1.2.0").unwrap().unwrap();
        assert_eq!(found.run.run_number, 6);
    }

    #[test]
    fn versions_follow_the_run_order_not_the_version_text() {
        let builds = vec![
            build(9, &["tool-1.9.0-linux.tar.gz"]),
            build(8, &["tool-1.10.0-linux.tar.gz"]),
        ];
        assert_eq!(
            versions(builds, Some(r"^tool-([\d.]+)-"), None).unwrap(),
            ["1.10.0", "1.9.0"]
        );
    }

    #[test]
    fn the_template_names_a_run_by_its_commit_date() {
        let builds = vec![build(5, &["tool-linux.tar.gz"])];
        let template = r#"{{ commit_date | date(format="%Y%m%d.%H%M%S") }}"#;
        assert_eq!(
            versions(builds, None, Some(template)).unwrap(),
            ["20260203.040505"]
        );
    }

    #[test]
    fn the_template_reads_the_run_and_the_matched_version() {
        let builds = vec![build(5, &["tool-1.2.0-linux.tar.gz"])];
        let template = "{{ matched_version }}+b{{ run_number }}.{{ run_id }}.{{ short_sha }}";
        assert_eq!(
            versions(builds, Some(r"^tool-([\d.]+)-"), Some(template)).unwrap(),
            ["1.2.0+b5.50.0005abc"]
        );
    }

    #[test]
    fn a_template_that_reads_a_missing_value_fails() {
        let builds = vec![build(5, &["tool-linux.tar.gz"])];
        let err = versions(builds, None, Some("{{ matched_version }}")).unwrap_err();
        assert!(err.to_string().contains("run 5"), "{err}");
    }

    fn write_zip(path: &Path, files: &[&str]) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for name in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut zip, name.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn a_locked_url_names_its_artifact() {
        let api = "https://api.github.com";
        let url = "https://api.github.com/repos/owner/tool/actions/artifacts/123/zip";
        assert_eq!(locked_artifact_id(url, api, "owner/tool"), Some(123));
        assert_eq!(locked_artifact_id(url, api, "owner/other"), None);
        let elsewhere = "https://example.com/repos/owner/tool/actions/artifacts/123/zip";
        assert_eq!(locked_artifact_id(elsewhere, api, "owner/tool"), None);
        let not_a_download = "https://api.github.com/repos/owner/tool/actions/artifacts/123";
        assert_eq!(locked_artifact_id(not_a_download, api, "owner/tool"), None);
    }

    #[test]
    fn an_upload_that_is_not_zipped_is_installed_as_is() {
        let dir = tempfile::tempdir().unwrap();
        let download = dir.path().join("tool-1.0.0-linux.tar.gz");
        std::fs::write(&download, b"\x1f\x8b\x08\x00").unwrap();
        assert_eq!(install_file(&download, None).unwrap(), download);
    }

    #[test]
    fn a_zipped_tree_is_installed_as_a_zip() {
        let dir = tempfile::tempdir().unwrap();
        let download = dir.path().join("tool-linux");
        write_zip(&download, &["bin/tool", "lib/tool.so"]);
        let file = install_file(&download, None).unwrap();
        assert_eq!(file, dir.path().join("tool-linux.zip"));
        assert!(file.exists());
    }

    #[test]
    fn a_zip_of_one_archive_is_installed_as_that_archive() {
        let dir = tempfile::tempdir().unwrap();
        let download = dir.path().join("tool-linux");
        write_zip(&download, &["tool-1.0.0-linux.tar.gz"]);
        let file = install_file(&download, None).unwrap();
        assert_eq!(file.file_name().unwrap(), "tool-1.0.0-linux.tar.gz");
        assert_eq!(std::fs::read(&file).unwrap(), b"tool-1.0.0-linux.tar.gz");
    }

    #[test]
    fn artifact_file_picks_one_file_from_the_zip() {
        let dir = tempfile::tempdir().unwrap();
        let download = dir.path().join("tool-linux");
        write_zip(
            &download,
            &[
                "tool-linux.deb",
                "tool-linux-extra.tar.gz",
                "tool-linux.tar.gz",
            ],
        );
        let file = install_file(&download, Some("tool-linux*.tar.gz")).unwrap();
        assert_eq!(file.file_name().unwrap(), "tool-linux.tar.gz");
        let err = install_file(&download, Some("*.rpm")).unwrap_err();
        assert!(err.to_string().contains("tool-linux.deb"), "{err}");
    }
}
