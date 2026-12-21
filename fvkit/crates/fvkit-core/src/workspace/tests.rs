use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    dir: PathBuf,
    store: Store,
    repo: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "fv-workspace-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]).unwrap();
        git(&repo, &["config", "user.name", "Workspace Test"]).unwrap();
        git(
            &repo,
            &["config", "user.email", "workspace@example.invalid"],
        )
        .unwrap();
        fs::write(repo.join("README"), "base\n").unwrap();
        fs::write(repo.join(".gitignore"), "ignored\n").unwrap();
        git(&repo, &["add", "."]).unwrap();
        git(&repo, &["commit", "-m", "base"]).unwrap();
        let root = dir.join("volume");
        fs::create_dir_all(&root).unwrap();
        let store = Store::new(root, dir.join("state"), dir.join("cache"));
        let f = Self { dir, store, repo };
        f.ok(
            "register",
            Action::RegisterRepository(RegisterRepository {
                repository: Some(Repository {
                    id: "desktop".into(),
                    host: "github.com".into(),
                    namespace: "fastverk/subgroup".into(),
                    name: "desktop".into(),
                    path: text(&f.repo).unwrap(),
                    ..Default::default()
                }),
            }),
        );
        f.ok(
            "project",
            Action::PutProject(PutProject {
                project: Some(ProjectSpec {
                    id: "fastverk".into(),
                    repository_ids: vec!["desktop".into()],
                    ..Default::default()
                }),
                expected_revision: 0,
            }),
        );
        f
    }
    fn apply(&self, id: &str, action: Action) -> WorkspaceOperation {
        self.store
            .apply(WorkspaceCommand {
                request_id: id.into(),
                action: Some(action),
            })
            .unwrap()
    }
    fn ok(&self, id: &str, action: Action) -> WorkspaceOperation {
        let o = self.apply(id, action);
        assert_eq!(o.phase, OperationPhase::Succeeded as i32, "{}", o.detail);
        o
    }
    fn provision(&self) -> Action {
        Action::Provision(ProvisionWorkspace {
            id: "task-1".into(),
            project_id: "fastverk".into(),
            display_name: "First task".into(),
            inputs: vec![RepositoryInput {
                repository_id: "desktop".into(),
                base_revision: "main".into(),
            }],
        })
    }
    fn workspace(&self) -> ManagedWorkspace {
        self.store.snapshot().unwrap().workspaces[0].clone()
    }
    fn release(&self) {
        let w = self.workspace();
        self.ok(
            "lease",
            Action::Lease(LeaseWorkspace {
                workspace_id: w.id.clone(),
                owner: "test".into(),
                expected_revision: w.revision,
                ttl_seconds: 60,
                ..Default::default()
            }),
        );
        let w = self.workspace();
        self.ok(
            "release",
            Action::Release(ReleaseWorkspace {
                workspace_id: w.id,
                owner: "test".into(),
                generation: 1,
                expected_revision: w.revision,
                abandonment_reason: "disposable test".into(),
                ..Default::default()
            }),
        );
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn pinned_base_normalized_paths_idempotency_and_build_context() {
    let f = Fixture::new();
    let initial = commit(&f.repo, "main").unwrap();
    git(&f.repo, &["checkout", "-b", "unrelated"]).unwrap();
    fs::write(f.repo.join("README"), "other branch\n").unwrap();
    git(&f.repo, &["commit", "-am", "unrelated"]).unwrap();
    let op = f.ok("provision", f.provision());
    assert_eq!(f.ok("provision", f.provision()), op);
    let w = f.workspace();
    let c = &w.checkouts[0];
    assert_eq!(c.base_commit, initial);
    assert_eq!(commit(Path::new(&c.path), "HEAD").unwrap(), initial);
    assert!(c
        .path
        .ends_with("workspaces/task-1/src/github.com/fastverk/subgroup/desktop"));
    assert!(f.store.root.join("projects/fastverk/project.pb").is_file());
    let mut changed = f.provision();
    if let Action::Provision(p) = &mut changed {
        p.display_name = "different".into();
    }
    assert!(f
        .store
        .apply(WorkspaceCommand {
            request_id: "provision".into(),
            action: Some(changed)
        })
        .is_err());
    let ctx = f.store.build_context("task-1").unwrap();
    assert!(ctx.requires_input_snapshot);
    assert!(!ctx.sources[0].dirty);
    fs::write(Path::new(&c.path).join("new-input"), "dirty").unwrap();
    assert!(f.store.build_context("task-1").unwrap().sources[0].dirty);
}
#[test]
fn path_escapes_and_duplicate_identity_are_blocked() {
    let f = Fixture::new();
    let mut action = f.provision();
    if let Action::Provision(p) = &mut action {
        p.id = "../escape".into();
    }
    assert_eq!(
        f.apply("escape", action).phase,
        OperationPhase::Blocked as i32
    );
    let r = f.store.snapshot().unwrap().repositories[0].clone();
    assert_eq!(
        f.apply(
            "duplicate",
            Action::RegisterRepository(RegisterRepository {
                repository: Some(Repository {
                    id: "another".into(),
                    ..r
                })
            })
        )
        .phase,
        OperationPhase::Blocked as i32
    );
    assert!(!f.store.root.join("escape").exists());
    #[cfg(unix)]
    {
        let target = f.store.root.join("workspaces");
        fs::remove_dir(&target).unwrap();
        std::os::unix::fs::symlink(&f.repo, &target).unwrap();
        assert_eq!(
            f.apply("symlink", f.provision()).phase,
            OperationPhase::Blocked as i32
        );
    }
}
#[test]
fn leases_fence_stale_owners_and_expiration_does_not_release() {
    let f = Fixture::new();
    f.ok("provision", f.provision());
    let w = f.workspace();
    f.ok(
        "owner",
        Action::Lease(LeaseWorkspace {
            workspace_id: w.id.clone(),
            owner: "alice".into(),
            expected_revision: w.revision,
            ttl_seconds: 60,
            ..Default::default()
        }),
    );
    let w = f.workspace();
    assert_eq!(
        f.apply(
            "competing",
            Action::Lease(LeaseWorkspace {
                workspace_id: w.id.clone(),
                owner: "bob".into(),
                expected_revision: w.revision,
                generation: 1,
                ttl_seconds: 60
            })
        )
        .phase,
        OperationPhase::Blocked as i32
    );
    assert_eq!(
        f.apply(
            "stale",
            Action::Release(ReleaseWorkspace {
                workspace_id: w.id.clone(),
                owner: "alice".into(),
                generation: 0,
                expected_revision: w.revision,
                abandonment_reason: "done".into(),
                ..Default::default()
            })
        )
        .phase,
        OperationPhase::Blocked as i32
    );
    let mut state = f.store.snapshot().unwrap();
    state.workspaces[0].lease.as_mut().unwrap().expires_at = 0;
    f.store.save(&mut state).unwrap();
    let inspected = f.store.inspect(&w.id).unwrap();
    assert!(!inspected.collectable);
    assert!(inspected
        .retention_reasons
        .iter()
        .any(|r| r.contains("explicitly released")));
    f.ok(
        "takeover",
        Action::Lease(LeaseWorkspace {
            workspace_id: w.id,
            owner: "bob".into(),
            expected_revision: w.revision,
            generation: 1,
            ttl_seconds: 60,
        }),
    );
    assert_eq!(f.workspace().lease.unwrap().generation, 2);
}
#[test]
fn dirty_ignored_locked_and_runtime_content_are_retained() {
    let f = Fixture::new();
    f.ok("provision", f.provision());
    f.release();
    let w = f.workspace();
    let path = Path::new(&w.checkouts[0].path);
    for (file, reason) in [
        ("untracked", "untracked content"),
        ("ignored", "ignored content"),
    ] {
        fs::write(path.join(file), "valuable").unwrap();
        let inspected = f.store.inspect(&w.id).unwrap();
        assert!(!inspected.collectable);
        assert!(
            inspected
                .retention_reasons
                .iter()
                .any(|r| r.contains(reason)),
            "{:?}",
            inspected.retention_reasons
        );
        fs::remove_file(path.join(file)).unwrap();
    }
    git(&f.repo, &["worktree", "lock", &w.checkouts[0].path]).unwrap();
    assert!(f
        .store
        .inspect(&w.id)
        .unwrap()
        .retention_reasons
        .iter()
        .any(|r| r.contains("locked")));
    git(&f.repo, &["worktree", "unlock", &w.checkouts[0].path]).unwrap();
    fs::write(Path::new(&w.path).join("run/service.log"), "preserve").unwrap();
    assert!(f
        .store
        .inspect(&w.id)
        .unwrap()
        .retention_reasons
        .iter()
        .any(|r| r.contains("unmanaged content")));
    let collect = Action::Collect(CollectWorkspace {
        workspace_id: w.id,
        expected_revision: w.revision,
    });
    assert_eq!(
        f.apply("collect", collect).phase,
        OperationPhase::Blocked as i32
    );
    assert!(path.exists());
}
#[test]
fn journal_lock_and_corruption_fail_closed() {
    let f = Fixture::new();
    let lock = File::options()
        .write(true)
        .open(f.store.state.join("writer.lock"))
        .unwrap();
    lock.lock().unwrap();
    assert!(f
        .store
        .apply(WorkspaceCommand {
            request_id: "blocked".into(),
            action: Some(f.provision())
        })
        .is_err());
    drop(lock);
    fs::write(f.store.state.join("catalog.pb"), b"corrupt").unwrap();
    assert!(f.store.snapshot().is_err());
}

#[test]
fn multi_repository_recovery_uses_recorded_pins_after_refs_advance() {
    let f = Fixture::new();
    let second = f.dir.join("second");
    git(
        &f.dir,
        &["clone", f.repo.to_str().unwrap(), second.to_str().unwrap()],
    )
    .unwrap();
    f.ok(
        "register-second",
        Action::RegisterRepository(RegisterRepository {
            repository: Some(Repository {
                id: "shared".into(),
                host: "github.com".into(),
                namespace: "another/group".into(),
                name: "desktop".into(),
                path: text(&second).unwrap(),
                ..Default::default()
            }),
        }),
    );
    f.ok(
        "project-update",
        Action::PutProject(PutProject {
            project: Some(ProjectSpec {
                id: "fastverk".into(),
                repository_ids: vec!["desktop".into(), "shared".into()],
                ..Default::default()
            }),
            expected_revision: 1,
        }),
    );
    let mut action = f.provision();
    if let Action::Provision(p) = &mut action {
        p.inputs.push(RepositoryInput {
            repository_id: "shared".into(),
            base_revision: "main".into(),
        });
    }
    f.ok("multi", action.clone());
    let before = f.workspace();
    assert_eq!(before.checkouts.len(), 2);
    git(&second, &["worktree", "remove", &before.checkouts[1].path]).unwrap();
    // Simulate a restart after the first worktree was created and pins saved.
    let mut state = f.store.snapshot().unwrap();
    state.workspaces[0].phase = WorkspacePhase::Provisioning as i32;
    state
        .operations
        .iter_mut()
        .find(|o| o.id == "multi")
        .unwrap()
        .phase = OperationPhase::Running as i32;
    f.store.save(&mut state).unwrap();
    fs::write(f.repo.join("README"), "new main\n").unwrap();
    git(&f.repo, &["commit", "-am", "main advanced"]).unwrap();
    f.ok("multi", action);
    let after = f.workspace();
    assert_eq!(before.checkouts, after.checkouts);
    assert_ne!(
        commit(&f.repo, "main").unwrap(),
        after.checkouts[0].base_commit
    );
    assert_eq!(
        commit(Path::new(&after.checkouts[1].path), "HEAD").unwrap(),
        after.checkouts[1].base_commit
    );
}

#[test]
fn collection_recovers_after_git_removal_and_preserves_branches() {
    let f = Fixture::new();
    f.ok("provision", f.provision());
    f.release();
    let w = f.workspace();
    // On hosts without reliable process observation the contract fails closed.
    if idle(Path::new(&w.path)).is_err() {
        assert!(!f.store.inspect(&w.id).unwrap().collectable);
        return;
    }
    assert!(f.store.inspect(&w.id).unwrap().collectable);
    let mut s = f.store.snapshot().unwrap();
    s.workspaces[0].phase = WorkspacePhase::Removing as i32;
    s.workspaces[0].checkouts[0].removal_started = true;
    f.store.save(&mut s).unwrap();
    git(&f.repo, &["worktree", "remove", &w.checkouts[0].path]).unwrap();
    f.ok(
        "collect",
        Action::Collect(CollectWorkspace {
            workspace_id: w.id,
            expected_revision: w.revision,
        }),
    );
    assert_eq!(f.workspace().phase, WorkspacePhase::Removed as i32);
    assert!(commit(&f.repo, &w.checkouts[0].branch).is_ok());
    assert!(Path::new(&w.path).join("workspace.pb").exists());
}

#[test]
fn normal_collection_and_live_process_protection() {
    let f = Fixture::new();
    f.ok("provision", f.provision());
    f.release();
    let w = f.workspace();
    if idle(Path::new(&w.path)).is_err() {
        assert!(!f.store.inspect(&w.id).unwrap().collectable);
        return;
    }
    let mut child = Command::new("sleep")
        .arg("30")
        .current_dir(&w.checkouts[0].path)
        .spawn()
        .unwrap();
    let observed = f.store.inspect(&w.id).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!observed.collectable);
    assert!(observed
        .retention_reasons
        .iter()
        .any(|r| r.contains("active processes")));
    f.ok(
        "collect",
        Action::Collect(CollectWorkspace {
            workspace_id: w.id,
            expected_revision: w.revision,
        }),
    );
    assert!(!Path::new(&w.checkouts[0].path).exists());
}

#[test]
fn integration_evidence_requires_actual_ancestry_and_retention() {
    let f = Fixture::new();
    f.ok("provision", f.provision());
    let w = f.workspace();
    f.ok(
        "lease",
        Action::Lease(LeaseWorkspace {
            workspace_id: w.id.clone(),
            owner: "test".into(),
            expected_revision: w.revision,
            ttl_seconds: 60,
            ..Default::default()
        }),
    );
    let path = Path::new(&w.checkouts[0].path);
    fs::write(path.join("README"), "feature\n").unwrap();
    git(path, &["commit", "-am", "feature"]).unwrap();
    let w = f.workspace();
    let release = Action::Release(ReleaseWorkspace {
        workspace_id: w.id.clone(),
        owner: "test".into(),
        expected_revision: w.revision,
        generation: 1,
        integrated_into: vec![RepositoryInput {
            repository_id: "desktop".into(),
            base_revision: "main".into(),
        }],
        ..Default::default()
    });
    assert_eq!(
        f.apply("release", release.clone()).phase,
        OperationPhase::Blocked as i32
    );
    git(&f.repo, &["merge", "--ff-only", &w.checkouts[0].branch]).unwrap();
    f.ok("release", release);
    assert_eq!(
        f.workspace().integration[0].source_commit,
        commit(path, "HEAD").unwrap()
    );
    let mut s = f.store.snapshot().unwrap();
    s.workspaces[0].collect_after = now() + 3600;
    f.store.save(&mut s).unwrap();
    assert!(f
        .store
        .inspect(&w.id)
        .unwrap()
        .retention_reasons
        .iter()
        .any(|r| r.contains("retained until")));
}

#[test]
fn legacy_removal_cannot_bypass_workspace_ownership() {
    let f = Fixture::new();
    f.ok("provision", f.provision());
    assert!(f
        .store
        .ensure_unmanaged(Path::new(&f.workspace().checkouts[0].path))
        .is_err());
    assert!(f.store.ensure_unmanaged(&f.repo).is_ok());
}

#[test]
fn credential_bearing_urls_never_enter_the_operation_journal() {
    let f = Fixture::new();
    let before = f.store.snapshot().unwrap();
    let command = WorkspaceCommand {
        request_id: "secret-url".into(),
        action: Some(Action::RegisterRepository(RegisterRepository {
            repository: Some(Repository {
                id: "new".into(),
                host: "github.com".into(),
                namespace: "fastverk".into(),
                name: "new".into(),
                clone_url: "https://token@example.invalid/fastverk/new.git".into(),
                ..Default::default()
            }),
        })),
    };
    assert!(f.store.apply(command).is_err());
    assert_eq!(f.store.snapshot().unwrap(), before);
}

// Relocation targets a standalone clone under the managed filesystem;
// the older fixture's desktop checkout deliberately lives outside it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn relocatable(f: &Fixture) -> (PathBuf, PathBuf, RelocateRepository) {
    let source = f.store.root.join("legacy/box");
    fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "-b", "main"]).unwrap();
    git(&source, &["config", "user.name", "Workspace Test"]).unwrap();
    git(
        &source,
        &["config", "user.email", "workspace@example.invalid"],
    )
    .unwrap();
    git(
        &source,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/box.git",
        ],
    )
    .unwrap();
    fs::write(source.join("README"), "base\n").unwrap();
    fs::write(source.join(".gitignore"), "generated\n").unwrap();
    git(&source, &["add", "."]).unwrap();
    git(&source, &["commit", "-m", "base"]).unwrap();
    let request = RelocateRepository {
        repository_id: "box".into(),
        expected_path: text(&source).unwrap(),
        expected_head: commit(&source, "HEAD").unwrap(),
    };
    f.ok(
        "register-box",
        Action::RegisterRepository(RegisterRepository {
            repository: Some(Repository {
                id: request.repository_id.clone(),
                host: "github.com".into(),
                namespace: "example".into(),
                name: "box".into(),
                path: request.expected_path.clone(),
                ..Default::default()
            }),
        }),
    );
    (
        source,
        f.store.root.join("repos/github.com/example/box"),
        request,
    )
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn relocates_standalone_repo_without_changing_refs_and_retries() {
    let f = Fixture::new();
    let (source, dest, r) = relocatable(&f);
    let refs = git(&source, &["show-ref"]).unwrap();
    let op = f.ok("move-box", Action::RelocateRepository(r.clone()));
    assert!(!source.exists());
    assert_eq!(git(&dest, &["show-ref"]).unwrap(), refs);
    assert_eq!(commit(&dest, "HEAD").unwrap(), r.expected_head);
    let s = f.store.snapshot().unwrap();
    assert_eq!(s.schema_version, 2);
    let repo = repo(&s, "box").unwrap();
    assert_eq!(repo.path, text(&dest).unwrap());
    assert_eq!(f.ok("move-box", Action::RelocateRepository(r.clone())), op);
    let mut changed = r;
    changed.expected_head = "0".repeat(40);
    assert!(f
        .store
        .apply(WorkspaceCommand {
            request_id: "move-box".into(),
            action: Some(Action::RelocateRepository(changed)),
        })
        .is_err());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn relocation_blocks_stale_dirty_ignored_and_occupied_destinations() {
    let f = Fixture::new();
    let (source, dest, r) = relocatable(&f);
    let mut changed = r.clone();
    changed.expected_head = "0".repeat(40);
    assert!(f
        .apply("stale-head", Action::RelocateRepository(changed))
        .detail
        .contains("HEAD changed"));
    fs::write(source.join("README"), "uncommitted\n").unwrap();
    assert!(f
        .apply("dirty", Action::RelocateRepository(r.clone()))
        .detail
        .contains("tracked edits"));
    git(&source, &["checkout", "--", "README"]).unwrap();
    fs::write(source.join("generated"), "ignored\n").unwrap();
    assert!(f
        .apply("ignored", Action::RelocateRepository(r.clone()))
        .detail
        .contains("ignored files"));
    fs::remove_file(source.join("generated")).unwrap();
    fs::create_dir_all(&dest).unwrap();
    assert!(f
        .apply("occupied", Action::RelocateRepository(r.clone()))
        .detail
        .contains("destination already exists"));
    assert!(source.exists());
    assert!(dest.exists());
    assert_eq!(
        repo(&f.store.snapshot().unwrap(), "box").unwrap().path,
        r.expected_path
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn relocation_blocks_linked_worktree_and_open_consumer() {
    let f = Fixture::new();
    let (source, dest, r) = relocatable(&f);
    let linked = f.dir.join("external-worktree");
    git(
        &source,
        &["worktree", "add", "--detach", &text(&linked).unwrap()],
    )
    .unwrap();
    assert!(f
        .apply("linked", Action::RelocateRepository(r.clone()))
        .detail
        .contains("Git worktrees"));
    git(&source, &["worktree", "remove", &text(&linked).unwrap()]).unwrap();
    let _held = File::open(source.join("README")).unwrap();
    assert!(f
        .apply("open", Action::RelocateRepository(r))
        .detail
        .contains("active processes"));
    assert!(source.exists());
    assert!(!dest.exists());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn journal_relocation(f: &Fixture, source: &Path, dest: &Path, r: RelocateRepository) {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(source).unwrap();
    let mut s = f.store.snapshot().unwrap();
    s.schema_version = 2;
    s.repositories
        .iter_mut()
        .find(|item| item.id == "box")
        .unwrap()
        .ready = false;
    s.operations.push(WorkspaceOperation {
        id: "resume-move".into(),
        command: Some(WorkspaceCommand {
            request_id: "resume-move".into(),
            action: Some(Action::RelocateRepository(r)),
        }),
        phase: OperationPhase::Running as i32,
        relocation_intent: Some(RelocationIntent {
            source: text(source).unwrap(),
            destination: text(dest).unwrap(),
            device: metadata.dev(),
            inode: metadata.ino(),
        }),
        ..Default::default()
    });
    f.store.save(&mut s).unwrap();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn relocation_recovers_after_interrupted_rename_without_adopting_replacement() {
    let f = Fixture::new();
    let (source, dest, r) = relocatable(&f);
    journal_relocation(&f, &source, &dest, r.clone());
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::rename(&source, &dest).unwrap();
    let real_repo = f.dir.join("moved-aside");
    fs::rename(&dest, &real_repo).unwrap();
    fs::create_dir(&dest).unwrap();
    assert!(f
        .apply("resume-move", Action::RelocateRepository(r.clone()))
        .detail
        .contains("identity changed"));
    assert!(repo(&f.store.snapshot().unwrap(), "box").is_err());
    fs::remove_dir(&dest).unwrap();
    fs::rename(&real_repo, &dest).unwrap();
    f.ok("resume-move", Action::RelocateRepository(r));
    assert_eq!(
        repo(&f.store.snapshot().unwrap(), "box").unwrap().path,
        text(&dest).unwrap()
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn relocation_recovers_when_interrupted_before_rename() {
    let f = Fixture::new();
    let (source, dest, r) = relocatable(&f);
    journal_relocation(&f, &source, &dest, r.clone());
    f.ok("resume-move", Action::RelocateRepository(r));
    assert!(!source.exists());
    assert!(dest.join(".git").is_dir());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn relocation_blocks_git_operation_and_escaping_reentry_link() {
    let f = Fixture::new();
    let (source, dest, mut r) = relocatable(&f);
    fs::write(source.join(".git/MERGE_HEAD"), &r.expected_head).unwrap();
    assert!(f
        .apply("in-progress", Action::RelocateRepository(r.clone()))
        .detail
        .contains("Git operation in progress"));
    fs::remove_file(source.join(".git/MERGE_HEAD")).unwrap();
    std::os::unix::fs::symlink("../box/README", source.join("reentry")).unwrap();
    git(&source, &["add", "reentry"]).unwrap();
    git(
        &source,
        &["commit", "-m", "relative link leaves and reenters repo"],
    )
    .unwrap();
    r.expected_head = commit(&source, "HEAD").unwrap();
    assert!(f
        .apply("escape", Action::RelocateRepository(r))
        .detail
        .contains("escaping symlink"));
    assert!(source.exists());
    assert!(!dest.exists());
}

#[test]
fn linked_retry_after_rename_preserves_index_and_local_files() {
    for interruption in 0..=2 {
        let f = Fixture::new();
        let (source, dest, r) = relocatable(&f);
        let wt = f.store.root.join("worktrees/task");
        git(
            &source,
            &["worktree", "add", "--detach", &text(&wt).unwrap()],
        )
        .unwrap();
        fs::write(wt.join("README"), "staged").unwrap();
        git(&wt, &["add", "README"]).unwrap();
        fs::write(wt.join("README"), "unstaged").unwrap();
        fs::write(wt.join("generated"), "ignored").unwrap();
        fs::write(wt.join("local"), "new").unwrap();
        let index = source.join(".git/worktrees/task/index");
        let bytes = fs::read(&index).unwrap();
        let peer = f.store.root.join("worktrees/peer");
        git(
            &source,
            &["worktree", "add", "--detach", &text(&peer).unwrap()],
        )
        .unwrap();
        let peer_index = fs::read(source.join(".git/worktrees/peer/index")).unwrap();
        if interruption > 0 {
            journal_relocation(&f, &source, &dest, r.clone());
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::rename(&source, &dest).unwrap();
            if interruption == 2 {
                fs::write(
                    dest.join(".git/worktrees/task/fastverk-relocation-gitfile.tmp"),
                    "partially written gitdir",
                )
                .unwrap();
                fs::write(
                    peer.join(".git"),
                    format!(
                        "gitdir: {}\n",
                        text(&dest.join(".git/worktrees/peer")).unwrap()
                    ),
                )
                .unwrap();
            }
        }
        let op = f.ok("resume-move", Action::RelocateRepository(r.clone()));
        assert_eq!(
            op,
            f.ok("resume-move", Action::RelocateRepository(r.clone()))
        );
        assert_eq!(
            fs::read(dest.join(".git/worktrees/task/index")).unwrap(),
            bytes
        );
        assert_eq!(
            fs::read(dest.join(".git/worktrees/peer/index")).unwrap(),
            peer_index
        );
        assert!(!dest
            .join(".git/worktrees/task/fastverk-relocation-gitfile.tmp")
            .exists());
        assert_eq!(commit(&peer, "HEAD").unwrap(), r.expected_head);
        assert_eq!(commit(&wt, "HEAD").unwrap(), r.expected_head);
        assert_eq!(git(&wt, &["show", ":README"]).unwrap(), "staged");
        for (name, expected) in [
            ("README", "unstaged"),
            ("generated", "ignored"),
            ("local", "new"),
        ] {
            assert_eq!(fs::read_to_string(wt.join(name)).unwrap(), expected);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn linked_post_rename_validation_failure_rolls_back() {
    let f = Fixture::new();
    let (source, dest, request) = relocatable(&f);
    let wt = f.store.root.join("worktrees/task");
    git(
        &source,
        &["worktree", "add", "--detach", &text(&wt).unwrap()],
    )
    .unwrap();
    journal_relocation(&f, &source, &dest, request.clone());
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::rename(&source, &dest).unwrap();
    fs::write(dest.join("README"), "late edit").unwrap();

    let result = f.apply("resume-move", Action::RelocateRepository(request.clone()));
    assert!(
        result.detail.contains("relocation rolled back"),
        "{}",
        result.detail
    );
    assert!(result.relocation_intent.is_none());
    assert!(!dest.exists());
    assert_eq!(
        fs::read_to_string(source.join("README")).unwrap(),
        "late edit"
    );
    assert_eq!(commit(&wt, "HEAD").unwrap(), request.expected_head);
    git(&source, &["restore", "README"]).unwrap();
    f.ok("resume-move", Action::RelocateRepository(request));
    assert!(dest.exists());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn linked_rollback_and_retry() {
    let f = Fixture::new();
    let (source, dest, r) = relocatable(&f);
    let wt = f.store.root.join("worktrees/task");
    git(
        &source,
        &["worktree", "add", "--detach", &text(&wt).unwrap()],
    )
    .unwrap();
    let ptr = fs::read(wt.join(".git")).unwrap();
    journal_relocation(&f, &source, &dest, r.clone());
    let snap = f.store.snapshot().unwrap();
    let intent = snap
        .operations
        .last()
        .unwrap()
        .relocation_intent
        .as_ref()
        .unwrap();
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::rename(&source, &dest).unwrap();
    fs::write(
        wt.join(".git"),
        format!(
            "gitdir: {}\n",
            text(&dest.join(".git/worktrees/task")).unwrap()
        ),
    )
    .unwrap();
    assert_eq!(commit(&wt, "HEAD").unwrap(), r.expected_head);
    relocate::rollback_pending(&f.store.root, intent).unwrap();
    relocate::rollback_pending(&f.store.root, intent).unwrap();
    assert_eq!(fs::read(wt.join(".git")).unwrap(), ptr);
    assert_eq!(commit(&wt, "HEAD").unwrap(), r.expected_head);
    f.ok("resume-move", Action::RelocateRepository(r.clone()));
    assert_eq!(commit(&wt, "HEAD").unwrap(), r.expected_head);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn linked_rejects_leased_repository() {
    let f = Fixture::new();
    let (source, dest, r) = relocatable(&f);
    f.ok(
        "box-project",
        Action::PutProject(PutProject {
            project: Some(ProjectSpec {
                id: "box-project".into(),
                repository_ids: vec!["box".into()],
                ..Default::default()
            }),
            expected_revision: 0,
        }),
    );
    f.ok(
        "create",
        Action::Provision(ProvisionWorkspace {
            id: "box-task".into(),
            project_id: "box-project".into(),
            display_name: "test".into(),
            inputs: vec![RepositoryInput {
                repository_id: "box".into(),
                base_revision: "main".into(),
            }],
        }),
    );
    f.ok(
        "lease-box",
        Action::Lease(LeaseWorkspace {
            workspace_id: "box-task".into(),
            owner: "test".into(),
            expected_revision: f.workspace().revision,
            ttl_seconds: 60,
            ..Default::default()
        }),
    );
    assert!(f
        .apply("blocked", Action::RelocateRepository(r))
        .detail
        .contains("registered workspaces"));
    assert!(source.exists() && !dest.exists());
}
