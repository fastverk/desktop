//! Conservative, resumable relocation of an idle standalone primary clone.
use super::*;
use rustix::fs::{renameat_with, RenameFlags};
use std::os::unix::fs::MetadataExt;

impl Store {
    pub(super) fn relocate(
        &self,
        s: &mut WorkspaceSnapshot,
        operation: usize,
        request: RelocateRepository,
    ) -> Result<()> {
        token(&request.repository_id)?;
        anyhow::ensure!(
            matches!(request.expected_head.len(), 40 | 64)
                && request.expected_head.bytes().all(|b| b.is_ascii_hexdigit()),
            "a full expected Git HEAD is required"
        );
        let i = s
            .repositories
            .iter()
            .position(|r| r.id == request.repository_id)
            .context("repository is not registered")?;
        let r = s.repositories[i].clone();
        token(&r.host)?;
        namespace(&r.namespace)?;
        token(&r.name)?;
        let from = Path::new(&request.expected_path);
        let to = self
            .root
            .join("repos")
            .join(&r.host)
            .join(&r.namespace)
            .join(&r.name);
        anyhow::ensure!(
            from == Path::new(&r.path),
            "registered path changed; get a fresh snapshot"
        );
        anyhow::ensure!(
            from != self.root && from.starts_with(&self.root),
            "source is outside the managed volume"
        );
        safe_path(&self.root)?;
        anyhow::ensure!(
            self.root.canonicalize()? == self.root,
            "managed volume is not canonical"
        );
        safe_path(from)?;
        safe_path(&to)?;
        let checkpoint = s.operations[operation].relocation_intent.clone();
        anyhow::ensure!(
            r.ready == checkpoint.is_none(),
            "repository unavailable or another relocation must be resumed"
        );
        anyhow::ensure!(
            !from.starts_with(self.root.join("workspaces")),
            "source is a managed task workspace"
        );
        if from == to {
            anyhow::ensure!(
                r.ready && commit(from, "HEAD")? == request.expected_head,
                "canonical repository HEAD changed"
            );
            return Ok(());
        }
        anyhow::ensure!(!overlaps(from, &to), "source and destination overlap");
        anyhow::ensure!(
            !s.repositories.iter().enumerate().any(|(j, other)| {
                j != i
                    && (overlaps(Path::new(&other.path), from)
                        || overlaps(Path::new(&other.path), &to))
            }),
            "source or destination overlaps another registered repository"
        );
        anyhow::ensure!(
            !s.workspaces.iter().any(|w| w.checkouts.iter().any(|c| {
                !c.removed
                    && (c.repository_id == r.id
                        || overlaps(Path::new(&c.path), from)
                        || overlaps(Path::new(&c.path), &to))
            })),
            "registered workspaces still use this repository"
        );
        let before = from.parent().context("source parent is required")?;
        let after = to.parent().context("destination parent is required")?;
        let workspace_dev = fs::metadata(&self.root)?.dev();
        let (intent, rename_needed) = match checkpoint {
            Some(intent) => {
                anyhow::ensure!(
                    intent.source == request.expected_path && Path::new(&intent.destination) == to,
                    "relocation journal does not match the request"
                );
                let source_exists = exists(from)?;
                let destination_exists = exists(&to)?;
                anyhow::ensure!(
                    source_exists != destination_exists,
                    "ambiguous relocation: exactly one of source and destination must exist"
                );
                matches_inode(if source_exists { from } else { &to }, &intent)?;
                (intent, source_exists)
            }
            None => {
                anyhow::ensure!(!exists(&to)?, "canonical destination already exists");
                check_links(&self.root, from, from, &to, false)?;
                inspect_primary(from, &r, &request.expected_head, workspace_dev)?;
                reject_parent_index(from)?;
                idle(from)?;
                let metadata = fs::metadata(from)?;
                let intent = RelocationIntent {
                    source: request.expected_path.clone(),
                    destination: text(&to)?,
                    device: metadata.dev(),
                    inode: metadata.ino(),
                };
                // Publish ready=false and the exact directory identity before renaming.
                s.repositories[i].ready = false;
                s.operations[operation].relocation_intent = Some(intent.clone());
                self.save(s)?;
                (intent, true)
            }
        };
        if rename_needed {
            fs::create_dir_all(after)?;
            safe_path(after)?;
            let before_fd = File::open(before)?;
            let after_fd = File::open(after)?;
            anyhow::ensure!(
                before_fd.metadata()?.dev() == workspace_dev
                    && after_fd.metadata()?.dev() == workspace_dev,
                "relocation must stay on the workspace filesystem"
            );
            // Parent dirs are opened before the no-clobber move, but a non-cooperating
            // editor can still race the last check. Require an idle maintenance window.
            check_links(&self.root, from, from, &to, false)?;
            inspect_primary(from, &r, &request.expected_head, workspace_dev)?;
            reject_parent_index(from)?;
            idle(from)?;
            matches_inode(from, &intent)?;
            renameat_with(
                &before_fd,
                from.file_name().context("source filename")?,
                &after_fd,
                to.file_name().context("destination filename")?,
                RenameFlags::NOREPLACE,
            )
            .context("move repository without overwriting an existing path")?;
        }
        // Reconcile a crash after rename without adopting a different directory
        // that happens to have the same origin or commit.
        let finish = (|| -> Result<()> {
            matches_inode(&to, &intent)?;
            check_links(&self.root, &to, from, &to, true)?;
            inspect_primary(&to, &r, &request.expected_head, workspace_dev)?;
            anyhow::ensure!(!exists(from)?, "source reappeared during relocation");
            File::open(before)?.sync_all()?;
            File::open(after)?.sync_all()?;
            Ok(())
        })();
        if let Err(error) = finish {
            if let Err(rollback) = rollback_pending(&self.root, &intent) {
                return Err(error.context(format!("rollback deferred: {rollback:#}")));
            }
            s.repositories[i].ready = true;
            s.operations[operation].relocation_intent = None;
            return Err(error.context("relocation rolled back"));
        }
        s.repositories[i].path = intent.destination;
        s.repositories[i].ready = true;
        // Store::apply persists this catalog switch and operation success together.
        Ok(())
    }
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
fn matches_inode(path: &Path, intent: &RelocationIntent) -> Result<()> {
    safe_path(path)?;
    let m = fs::symlink_metadata(path)?;
    anyhow::ensure!(
        m.is_dir() && m.dev() == intent.device && m.ino() == intent.inode,
        "repository directory identity changed; do not adopt this path"
    );
    Ok(())
}
fn reject_parent_index(path: &Path) -> Result<()> {
    for parent in path.ancestors().skip(1) {
        if exists(&parent.join(".git"))? {
            let rel = text(path.strip_prefix(parent)?)?;
            anyhow::ensure!(
                git(parent, &["--literal-pathspecs", "ls-files", "--", &rel])?.is_empty(),
                "source is tracked by an enclosing repository"
            );
            break;
        }
    }
    Ok(())
}

fn inspect_primary(path: &Path, repo: &Repository, head: &str, device: u64) -> Result<()> {
    safe_path(path)?;
    let dotgit = path.join(".git");
    safe_path(&dotgit)?;
    anyhow::ensure!(
        path.canonicalize()? == path && dotgit.is_dir(),
        "ordinary primary checkout required"
    );
    anyhow::ensure!(
        git(path, &["rev-parse", "--show-toplevel"])? == text(path)?
            && git(
                path,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"]
            )? == text(&dotgit)?,
        "repository has non-local or mismatched Git storage"
    );
    let expected_https = format!("https://{}/{}/{}.git", repo.host, repo.namespace, repo.name);
    let expected_ssh = format!("git@{}:{}/{}.git", repo.host, repo.namespace, repo.name);
    let origin = git(path, &["config", "--local", "--get", "remote.origin.url"])?;
    anyhow::ensure!(
        origin == expected_https || origin == expected_ssh,
        "origin does not match catalog identity"
    );
    anyhow::ensure!(commit(path, "HEAD")? == head, "repository HEAD changed");
    let config = git(path, &["config", "--local", "--name-only", "--list"])?;
    anyhow::ensure!(
        !config.lines().any(|key| {
            matches!(
                key,
                "core.worktree"
                    | "core.hookspath"
                    | "extensions.partialclone"
                    | "extensions.worktreeconfig"
                    | "include.path"
            ) || key.starts_with("includeif.")
        }),
        "custom Git storage, hooks or includes require manual review"
    );
    for relative in [
        ".gitmodules",
        ".git/shallow",
        ".git/objects/info/alternates",
        ".git/objects/info/http-alternates",
    ] {
        anyhow::ensure!(
            !exists(&path.join(relative))?,
            "submodules, shallow clones or alternate object stores require manual review"
        );
    }
    let listing = git(path, &["worktree", "list", "--porcelain"])?;
    let mut lines = listing.lines();
    anyhow::ensure!(
        lines.next() == Some(format!("worktree {}", path.display()).as_str())
            && !lines.any(|l| l.starts_with("locked") || l.starts_with("prunable")),
        "linked, locked, or unverified Git worktrees require manual review"
    );
    for marker in [
        "index.lock",
        "config.lock",
        "packed-refs.lock",
        "shallow.lock",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_START",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ] {
        anyhow::ensure!(!exists(&dotgit.join(marker))?, "Git operation in progress");
    }
    anyhow::ensure!(
        git(
            path,
            &[
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
                "--ignored=matching",
                "--ignore-submodules=none"
            ]
        )?
        .is_empty(),
        "working tree contains tracked edits, untracked or ignored files"
    );
    verify_local_tree(path, device)
}

// Avoid changing the meaning of relative links or carrying mounted directories
// or embedded repositories into the canonical backing store.
fn verify_local_tree(root: &Path, device: u64) -> Result<()> {
    let dotgit = root.join(".git");
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let m = fs::symlink_metadata(&path)?;
        anyhow::ensure!(m.dev() == device, "nested mount or different filesystem");
        if m.file_type().is_symlink() {
            anyhow::ensure!(
                local_link(root, &path)? && path.canonicalize()?.starts_with(root),
                "absolute or escaping symlink"
            );
        } else if m.is_dir() {
            for entry in fs::read_dir(&path)? {
                let entry = entry?;
                let child = entry.path();
                anyhow::ensure!(
                    entry.file_name() != ".git" || child == dotgit,
                    "embedded repository requires manual review"
                );
                pending.push(child);
            }
        } else {
            anyhow::ensure!(m.is_file(), "special file requires manual review");
        }
    }
    Ok(())
}

fn local_link(root: &Path, path: &Path) -> Result<bool> {
    let mut depth = path
        .parent()
        .context("link parent")?
        .strip_prefix(root)?
        .components()
        .count();
    for component in fs::read_link(path)?.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => (),
            Component::ParentDir if depth != 0 => depth -= 1,
            _ => return Ok(false),
        }
    }
    Ok(true)
}

// Only unmanaged worktrees in the legacy root are eligible. Derive both
// valid pointer values from the journal so a partial update is resumable.
fn check_links(root: &Path, primary: &Path, from: &Path, to: &Path, repair: bool) -> Result<()> {
    let admins = primary.join(".git/worktrees");
    safe_path(&admins)?;
    if !exists(&admins)? {
        return Ok(());
    }
    let mut changes = Vec::new();
    for item in fs::read_dir(&admins)? {
        let item = item?;
        let admin = item.path();
        safe_path(&admin)?;
        token(&text(Path::new(&item.file_name()))?)?;
        let back = admin.join("gitdir");
        safe_path(&back)?;
        anyhow::ensure!(
            !exists(&admin.join("locked"))? && !exists(&admin.join("index.lock"))?,
            "linked worktree locked"
        );
        anyhow::ensure!(
            fs::read_to_string(admin.join("commondir"))? == "../..\n",
            "unexpected common directory"
        );
        let marker = PathBuf::from(fs::read_to_string(back)?.trim_end_matches('\n'));
        safe_path(&marker)?;
        let wt = marker.parent().context("bad worktree path")?;
        anyhow::ensure!(
            wt.starts_with(root.join("worktrees"))
                && !overlaps(wt, from)
                && !overlaps(wt, to)
                && marker == wt.join(".git"),
            "Git worktrees outside legacy root are unsupported"
        );
        let meta = fs::metadata(&marker)?;
        anyhow::ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && meta.uid() == fs::metadata(primary)?.uid()
                && meta.mode() & 0o022 == 0,
            "unsafe gitfile"
        );
        idle(wt)?;
        let ptr = |base: &Path| {
            format!(
                "gitdir: {}\n",
                base.join(".git/worktrees").join(item.file_name()).display()
            )
        };
        let current = fs::read_to_string(&marker)?;
        anyhow::ensure!(
            current == ptr(from) || (repair && current == ptr(to)),
            "unexpected linked Git pointer"
        );
        if repair && current != ptr(to) {
            changes.push((admin, marker, current, ptr(to), meta));
        }
    }
    for (admin, marker, old, new, meta) in changes {
        let wt = marker.parent().unwrap();
        idle(wt)?;
        // Keep incomplete writes out of the linked checkout. The writer lock
        // serializes this reserved path across retries and daemon restarts.
        let tmp = admin.join("fastverk-relocation-gitfile.tmp");
        if exists(&tmp)? {
            let pending = fs::symlink_metadata(&tmp)?;
            anyhow::ensure!(
                pending.is_file()
                    && pending.nlink() == 1
                    && pending.uid() == meta.uid()
                    && pending.mode() & 0o022 == 0,
                "unsafe temporary gitfile"
            );
            fs::remove_file(&tmp)?;
        }
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.set_permissions(meta.permissions())?;
        file.write_all(new.as_bytes())?;
        file.sync_all()?;
        anyhow::ensure!(
            fs::metadata(&marker)?.ino() == meta.ino() && fs::read_to_string(&marker)? == old,
            "gitfile changed"
        );
        fs::rename(&tmp, &marker)?;
        File::open(wt)?.sync_all()?;
        File::open(&admin)?.sync_all()?;
    }
    Ok(())
}

// For an interrupted move only, under the store writer lock. Never roll
// back a published catalog entry. Reconcile the journal before publishing.
pub(super) fn rollback_pending(root: &Path, intent: &RelocationIntent) -> Result<()> {
    let from = Path::new(&intent.source);
    let to = Path::new(&intent.destination);
    safe_path(from)?;
    safe_path(to)?;
    anyhow::ensure!(exists(from)? != exists(to)?, "ambiguous relocation");
    let current = if exists(to)? { to } else { from };
    matches_inode(current, intent)?;
    idle(current)?;
    check_links(root, current, to, from, true)?;
    if current == to {
        let a = File::open(to.parent().context("missing parent")?)?;
        let b = File::open(from.parent().context("missing parent")?)?;
        renameat_with(
            &a,
            to.file_name().unwrap(),
            &b,
            from.file_name().unwrap(),
            RenameFlags::NOREPLACE,
        )?;
    }
    File::open(from.parent().context("missing source parent")?)?.sync_all()?;
    if let Some(parent) = to.parent().filter(|parent| parent.exists()) {
        File::open(parent)?.sync_all()?;
    }
    matches_inode(from, intent)
}
