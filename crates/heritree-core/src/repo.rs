use std::path::{Path, PathBuf};

use gix::bstr::ByteSlice;
use gix::refs::Category;
use gix::revision::walk::Sorting;
use gix::traverse::commit::simple::CommitTimeOrder;

use crate::{
    BranchUpstream, CommitInfo, Error, FileStatus, HeadInfo, RefInfo, RefKind, RepoInfo, RepoState,
    Result, git_cli, graph, status,
};

/// An open repository.
pub struct Repository {
    pub(crate) inner: gix::Repository,
}

impl Repository {
    /// Opens the repository containing `path`, searching parent folders like `git` does.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let inner = gix::discover(path).map_err(|e| Error::NotARepository {
            path: path.to_owned(),
            reason: e.to_string(),
        })?;
        Ok(Self { inner })
    }

    pub fn info(&self) -> Result<RepoInfo> {
        let workdir = self.inner.workdir().map(display_path);
        let git_dir = display_path(self.inner.git_dir());
        let name = Path::new(workdir.as_deref().unwrap_or(&git_dir))
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        let head = self.inner.head().map_err(Error::git)?;
        let head = HeadInfo {
            branch: head
                .referent_name()
                .map(|n| n.shorten().to_str_lossy().into_owned()),
            id: head.id().map(|id| id.to_string()),
            detached: head.is_detached(),
            unborn: head.is_unborn(),
        };

        let upstream = if head.branch.is_some() && !head.unborn {
            self.upstream()
        } else {
            None
        };
        Ok(RepoInfo {
            name,
            git_dir,
            workdir,
            head,
            state: self.state(),
            upstream,
        })
    }

    /// The folder git commands run in: the working tree, or the git dir of a bare repository.
    pub(crate) fn dir(&self) -> &Path {
        self.inner.workdir().unwrap_or_else(|| self.inner.git_dir())
    }

    pub(crate) fn workdir(&self) -> Result<PathBuf> {
        self.inner.workdir().map(Path::to_owned).ok_or(Error::Bare)
    }

    /// Runs a read-only git command in the repository.
    pub(crate) fn git(&self, args: &[&str]) -> Result<String> {
        let out = git_cli::run(self.dir(), args)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Runs a git command that changes the repository, and logs it.
    pub(crate) fn exec(&self, args: &[&str]) -> Result<String> {
        let out = git_cli::exec(self.dir(), args, None)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    pub(crate) fn exec_with_input(&self, args: &[&str], input: &[u8]) -> Result<String> {
        let out = git_cli::exec(self.dir(), args, Some(input))?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// A merge, rebase, cherry-pick or revert that stopped on conflicts.
    pub fn state(&self) -> Option<RepoState> {
        let dir = self.inner.git_dir();
        if dir.join("rebase-merge").exists() || dir.join("rebase-apply").exists() {
            Some(RepoState::Rebasing)
        } else if dir.join("MERGE_HEAD").exists() {
            Some(RepoState::Merging)
        } else if dir.join("CHERRY_PICK_HEAD").exists() {
            Some(RepoState::CherryPicking)
        } else if dir.join("REVERT_HEAD").exists() {
            Some(RepoState::Reverting)
        } else {
            None
        }
    }

    fn upstream(&self) -> Option<BranchUpstream> {
        let name = self
            .git(&[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}",
            ])
            .ok()?;
        let counts = self
            .git(&["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
            .ok()?;
        let mut parts = counts.split_whitespace().map(|n| n.parse().unwrap_or(0));
        Some(BranchUpstream {
            name: name.trim().to_owned(),
            ahead: parts.next().unwrap_or(0),
            behind: parts.next().unwrap_or(0),
        })
    }

    /// Local branches, remote-tracking branches and tags, sorted by kind then name.
    pub fn refs(&self) -> Result<Vec<RefInfo>> {
        let platform = self.inner.references().map_err(Error::git)?;
        let mut refs = Vec::new();
        for reference in platform.all().map_err(Error::git)? {
            let mut reference = reference.map_err(Error::git)?;
            let name = reference.name();
            let kind = match name.category() {
                Some(Category::LocalBranch) => RefKind::LocalBranch,
                Some(Category::RemoteBranch) => RefKind::RemoteBranch,
                Some(Category::Tag) => RefKind::Tag,
                _ => continue,
            };
            let full_name = name.as_bstr().to_str_lossy().into_owned();
            let short_name = name.shorten().to_str_lossy().into_owned();
            // `origin/HEAD` only points at another remote branch.
            if kind == RefKind::RemoteBranch && short_name.ends_with("/HEAD") {
                continue;
            }
            let Ok(target) = reference.peel_to_id() else {
                continue;
            };
            refs.push(RefInfo {
                name: full_name,
                short_name,
                kind,
                target: target.to_string(),
            });
        }
        refs.sort_by(|a, b| (a.kind, &a.short_name).cmp(&(b.kind, &b.short_name)));
        Ok(refs)
    }

    /// The newest `limit` commits reachable from any branch, tag or HEAD, in
    /// graph order (children before parents).
    pub fn log(&self, limit: usize) -> Result<Vec<CommitInfo>> {
        let mut tips: Vec<gix::ObjectId> = Vec::new();
        if let Ok(head) = self.inner.head_id() {
            tips.push(head.detach());
        }
        for r in self.refs()? {
            let Ok(id) = gix::ObjectId::from_hex(r.target.as_bytes()) else {
                continue;
            };
            // Tags can point at trees or blobs; only commits start a walk.
            let is_commit = self
                .inner
                .find_object(id)
                .map(|o| o.kind == gix::object::Kind::Commit);
            if is_commit.unwrap_or(false) && !tips.contains(&id) {
                tips.push(id);
            }
        }
        if tips.is_empty() {
            return Ok(Vec::new());
        }

        let walk = self
            .inner
            .rev_walk(tips)
            .sorting(Sorting::ByCommitTime(CommitTimeOrder::NewestFirst))
            .all()
            .map_err(Error::git)?;

        let mut commits = Vec::new();
        for info in walk.take(limit) {
            let info = info.map_err(Error::git)?;
            let commit = info.object().map_err(Error::git)?;
            let author = commit.author().map_err(Error::git)?.trim();
            let id = info.id;
            commits.push(CommitInfo {
                id: id.to_string(),
                short_id: id.to_hex_with_len(7).to_string(),
                parents: info.parent_ids.iter().map(|p| p.to_string()).collect(),
                summary: commit
                    .message()
                    .map_err(Error::git)?
                    .summary()
                    .to_str_lossy()
                    .into_owned(),
                author_name: author.name.to_str_lossy().into_owned(),
                author_email: author.email.to_str_lossy().into_owned(),
                author_time: author.time().map(|t| t.seconds).unwrap_or_default(),
                commit_time: info.commit_time(),
            });
        }
        Ok(graph::topo_order(commits))
    }

    /// Changes in the index and the working tree.
    pub fn status(&self) -> Result<Vec<FileStatus>> {
        let workdir = self.inner.workdir().ok_or(Error::Bare)?;
        let output = git_cli::run(workdir, status::ARGS)?;
        status::parse_porcelain_v2(&output)
    }
}

/// Paths go to the UI as strings with the platform's own separators.
fn display_path(path: &Path) -> String {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    simplify_verbatim(&path.display().to_string())
}

/// canonicalize() on Windows returns verbatim paths: `\\?\C:\repo`, or
/// `\\?\UNC\server\share\repo` for network shares, mapped drives and WSL
/// (`\\wsl$\...`). Turns them back into the usual form. Only dropping the
/// `\\?\` prefix would leave `UNC\server\...`, which is no path at all.
fn simplify_verbatim(text: &str) -> String {
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    match text.strip_prefix(r"\\?\") {
        // Only drive paths (`C:\…`); other verbatim forms keep their prefix.
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_owned(),
        _ => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::simplify_verbatim;

    #[test]
    fn verbatim_paths_become_ordinary_ones() {
        assert_eq!(simplify_verbatim(r"\\?\C:\src\app"), r"C:\src\app");
        assert_eq!(
            simplify_verbatim(r"\\?\UNC\nas\share\app"),
            r"\\nas\share\app"
        );
        assert_eq!(
            simplify_verbatim(r"\\?\UNC\wsl$\Ubuntu\home\me\app"),
            r"\\wsl$\Ubuntu\home\me\app"
        );
        assert_eq!(simplify_verbatim("/home/me/app"), "/home/me/app");
    }
}
