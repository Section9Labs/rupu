//! Exact definition ownership for an operator-reviewed detached cycle.
use crate::{Refusal, ResolvedAutoflowWorkflow};
use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourcePin {
    pub path: PathBuf,
    pub root: PathBuf,
    pub scope: String,
    pub revision: String,
}

pub fn revision(raw: &str) -> String {
    format!("{:x}", Sha256::digest(raw.as_bytes()))
}

/// Open the file once without following its last path component or blocking on
/// a FIFO; enforce both descriptor kind and a byte ceiling even if it grows.
pub fn read_source(path: &Path) -> anyhow::Result<String> {
    #[cfg(unix)]
    let file = std::fs::File::from(rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?);
    #[cfg(not(unix))]
    let file = std::fs::File::open(path)?;
    read_file(file)
}

fn read_file(file: std::fs::File) -> anyhow::Result<String> {
    use std::io::Read;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > 1024 * 1024 {
        return Err(Refusal::Invalid(
            "autoflow source must be a regular file of at most 1 MiB".into(),
        )
        .into());
    }
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err(Refusal::Invalid("autoflow source exceeds 1 MiB".into()).into());
    }
    Ok(String::from_utf8(bytes)?)
}

impl SourcePin {
    pub fn read(&self) -> anyhow::Result<String> {
        if !matches!(self.scope.as_str(), "global" | "project")
            || self.revision.len() != 64
            || !self
                .revision
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(Refusal::Invalid("invalid exact autoflow source pin".into()).into());
        }
        let root = self.root.canonicalize()?;
        let path = self.path.canonicalize()?;
        if !path.starts_with(&root) || path.parent() != Some(root.as_path()) {
            return Err(Refusal::Invalid(
                "autoflow source escapes its selected definition directory".into(),
            )
            .into());
        }
        #[cfg(unix)]
        let raw = {
            let dir = rustix::fs::open(
                &root,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )?;
            let file = rustix::fs::openat(
                &dir,
                self.path.file_name().context("missing source filename")?,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )?;
            read_file(std::fs::File::from(file))?
        };
        #[cfg(not(unix))]
        let raw = read_source(&self.path)?;
        if revision(&raw) != self.revision {
            return Err(Refusal::Conflict(
                "autoflow revision changed; review the selected source again".into(),
            )
            .into());
        }
        Ok(raw)
    }

    /// Resolve only the pinned file, then use the already verified source bytes
    /// for execution. Never fall back to another same-named workflow.
    pub fn resolve(
        &self,
        global: &Path,
        pwd: &Path,
        name: &str,
        target: &str,
        repo: Option<&str>,
    ) -> anyhow::Result<ResolvedAutoflowWorkflow> {
        let raw = self.read()?;
        let issue = crate::refs::parse_full_issue_target(target)?;
        let path = self.path.canonicalize()?;
        let workflow =
            rupu_orchestrator::Workflow::parse(&raw).context("selected autoflow source")?;
        if workflow.name != name || !workflow.autoflow.as_ref().is_some_and(|a| a.enabled) {
            bail!("selected autoflow is not enabled or its name changed");
        }
        let requested_repo = crate::refs::normalize_repo_filter(repo)?;
        let (project_root, preferred_checkout, repo_ref) = if self.scope == "project" {
            let root = self
                .root
                .parent()
                .and_then(|p| p.parent())
                .context("invalid project workflow directory")?
                .canonicalize()?;
            if pwd.canonicalize()? != root {
                bail!("selected project working directory changed");
            }
            let cfg = crate::visible::resolve_config_in(global, Some(&root), &root)?;
            let bound = cfg
                .autoflow
                .repo
                .clone()
                .or_else(|| {
                    rupu_scm::checkout::repo_of_checkout(&root)
                        .ok()
                        .map(|r| rupu_scm::checkout::canonical_repo_ref(&r))
                })
                .context("selected project has no repository binding")?;
            let bound =
                crate::refs::normalize_repo_filter(Some(&bound))?.context("missing repository")?;
            if requested_repo.as_ref().is_some_and(|r| r != &bound) {
                bail!("requested repository differs from selected project");
            }
            (Some(root.clone()), root, bound)
        } else {
            if self.root.canonicalize()? != global.join("workflows").canonicalize()? {
                bail!("global definition directory changed");
            }
            let cfg = crate::visible::resolve_config(global, None)?;
            let binding = requested_repo
                .or(cfg.autoflow.repo)
                .context("select a repository for this global autoflow")?;
            let registry = rupu_workspace::RepoRegistryStore {
                root: crate::paths::repos_dir(global),
            };
            let tracked = registry
                .load(&binding)?
                .context("selected repository has no tracked checkout")?;
            let checkout = PathBuf::from(tracked.preferred_path).canonicalize()?;
            let project =
                crate::paths::project_root_for(&checkout)?.or_else(|| Some(checkout.clone()));
            (project, checkout, binding)
        };
        let entry = crate::VisibleAutoflowWorkflow {
            scope: self.scope.clone(),
            name: name.into(),
            workflow: workflow.clone(),
            workflow_path: path.clone(),
            project_root: project_root.clone(),
            repo_ref: Some(repo_ref.clone()),
            preferred_checkout: Some(preferred_checkout.clone()),
        };
        if !crate::visible::issue_matches_visible_source(&issue, &entry) {
            return Err(Refusal::Conflict(
                "issue does not match the selected autoflow source".into(),
            )
            .into());
        }
        let cfg = crate::visible::resolve_config_in(
            global,
            project_root.as_deref(),
            &preferred_checkout,
        )?;
        if cfg.autoflow.enabled == Some(false) {
            bail!("autoflow is disabled by the selected configuration");
        }
        let resolved = ResolvedAutoflowWorkflow {
            scope: self.scope.clone(),
            name: name.into(),
            workflow,
            workflow_path: path,
            project_root,
            repo_ref,
            preferred_checkout,
            cfg,
        };
        self.read()?;
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pin_refuses_replacement_and_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let p = root.path().join("task.yaml");
        std::fs::write(&p, "original").unwrap();
        let mut pin = SourcePin {
            path: p.clone(),
            root: root.path().into(),
            scope: "project".into(),
            revision: revision("original"),
        };
        assert_eq!(pin.read().unwrap(), "original");
        std::fs::write(&p, "changed").unwrap();
        assert!(pin.read().is_err());
        let other = outside.path().join("task.yaml");
        std::fs::write(&other, "original").unwrap();
        pin.path = other;
        assert!(pin.read().is_err());
    }
    #[cfg(unix)]
    #[test]
    fn pin_refuses_same_content_symlink() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("other.yaml");
        let source = root.path().join("task.yaml");
        std::fs::write(&target, "original").unwrap();
        std::os::unix::fs::symlink(&target, &source).unwrap();
        let pin = SourcePin {
            path: source,
            root: root.path().into(),
            scope: "project".into(),
            revision: revision("original"),
        };
        assert!(pin.read().is_err());
    }
}
