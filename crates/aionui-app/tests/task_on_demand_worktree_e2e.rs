//! On-demand task worktrees and lightweight non-git task execution, real git
//! and the real router.

mod common;

use std::path::Path;
use std::process::Command;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tower::ServiceExt;

use common::{body_json, get_with_token, json_with_token, setup_and_login};

const ASSISTANT: &str = "on-demand-wt-assistant";

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args([
            "-c",
            "user.email=dev@example.com",
            "-c",
            "user.name=Dev",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

struct Fx {
    app: axum::Router,
    token: String,
    csrf: String,
    services: aionui_app::AppServices,
    _tmp: tempfile::TempDir,
    root: std::path::PathBuf,
}

async fn setup() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let db = aionui_db::init_database_memory().await.unwrap();
    let data = root.join("data");
    let config = aionui_app::AppConfig {
        data_dir: data.clone(),
        work_dir: data.clone(),
        ..Default::default()
    };
    let services = aionui_app::AppServices::from_config(db, &config).await.unwrap();
    let mut app = aionui_app::create_router(&services).await.expect("router");
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "password123").await;
    let resp = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            "/api/assistants",
            json!({ "id": ASSISTANT, "name": "On-demand WT", "agent_id": "2d23ff1c" }),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert!(resp.status() == StatusCode::CREATED || resp.status() == StatusCode::CONFLICT);
    Fx {
        app,
        token,
        csrf,
        services,
        _tmp: tmp,
        root,
    }
}

impl Fx {
    async fn call(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = self
            .app
            .clone()
            .oneshot(json_with_token(method, uri, body, &self.token, &self.csrf))
            .await
            .unwrap();
        let status = resp.status();
        (status, body_json(resp).await)
    }

    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        let resp = self
            .app
            .clone()
            .oneshot(get_with_token(uri, &self.token))
            .await
            .unwrap();
        let status = resp.status();
        (status, body_json(resp).await)
    }

    async fn create_task(&self, repo: &Path, mode: Option<&str>) -> String {
        let mut body = json!({
            "title": "Task",
            "mode": "agent",
            "objective": "Do it",
            "status": "ready",
            "agent_type": "2d23ff1c",
            "assistant_id": ASSISTANT,
            "repo_path": repo,
        });
        if let Some(mode) = mode {
            body["worktree_mode"] = json!(mode);
        }
        let (status, created) = self.call("POST", "/api/task-sessions", body).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        created["data"]["id"].as_str().unwrap().to_owned()
    }

    async fn worktree_rows(&self, task: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM task_worktrees WHERE task_session_id = ?")
            .bind(task)
            .fetch_one(self.services.database.pool())
            .await
            .unwrap()
    }

    async fn fanout_group(&self, task: &str) -> Option<String> {
        sqlx::query_scalar("SELECT fanout_group_id FROM task_sessions WHERE id = ?")
            .bind(task)
            .fetch_one(self.services.database.pool())
            .await
            .unwrap()
    }

    async fn conversation_extra(&self, task: &str) -> Option<Value> {
        let conversation: Option<String> = sqlx::query_scalar("SELECT conversation_id FROM task_sessions WHERE id = ?")
            .bind(task)
            .fetch_one(self.services.database.pool())
            .await
            .unwrap();
        let conversation = conversation?;
        let extra: String = sqlx::query_scalar("SELECT extra FROM conversations WHERE id = ?")
            .bind(conversation)
            .fetch_one(self.services.database.pool())
            .await
            .unwrap();
        serde_json::from_str(&extra).ok()
    }
}

fn init_repo(path: &Path) -> bool {
    std::fs::create_dir_all(path).unwrap();
    if git(path, &["init", "-q", "-b", "main"]).is_none() {
        return false;
    }
    std::fs::write(path.join("README.md"), "hello\n").unwrap();
    git(path, &["add", "."]).unwrap();
    git(path, &["commit", "-q", "-m", "init"]).unwrap();
    true
}

#[tokio::test]
async fn non_git_workspace_task_starts_lightweight_without_a_worktree() {
    let fx = setup().await;
    let folder = fx.root.join("plain-folder");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("notes.txt"), "x").unwrap();
    let task = fx.create_task(&folder, None).await;
    let (status, started) = fx
        .call("POST", &format!("/api/task-sessions/{task}/start"), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(started["data"]["state"], "started", "{started}");
    assert_eq!(fx.worktree_rows(&task).await, 0);
    assert_eq!(fx.fanout_group(&task).await, None);
    let extra = fx.conversation_extra(&task).await.expect("conversation bound");
    assert_eq!(
        std::fs::canonicalize(extra["workspace"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&folder).unwrap()
    );

    let (status, error) = fx
        .call("POST", &format!("/api/task-sessions/{task}/worktree"), json!({}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert!(error.to_string().contains("NOT_A_REPOSITORY"), "{error}");
    assert_eq!(fx.worktree_rows(&task).await, 0);
}

#[tokio::test]
async fn on_demand_mode_skips_eager_worktree_then_provisions_a_real_one() {
    let fx = setup().await;
    let repo = fx.root.join("repo");
    if !init_repo(&repo) {
        eprintln!("git not available; skipping");
        return;
    }
    let task = fx.create_task(&repo, Some("on_demand")).await;
    let (status, started) = fx
        .call("POST", &format!("/api/task-sessions/{task}/start"), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(
        fx.worktree_rows(&task).await,
        0,
        "on_demand must not create a worktree at start"
    );
    assert_eq!(fx.fanout_group(&task).await, None);
    let extra = fx.conversation_extra(&task).await.expect("conversation bound");
    assert!(extra.get("worktree_id").is_none(), "{extra}");

    let (status, provisioned) = fx
        .call("POST", &format!("/api/task-sessions/{task}/worktree"), json!({}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{provisioned}");
    let data = &provisioned["data"];
    assert_eq!(data["worktree_mode"], "on_demand");
    assert_eq!(data["worktree"]["status"], "ready");
    assert_eq!(data["task"]["id"], task.as_str());
    let path = data["worktree"]["path"].as_str().unwrap();
    assert!(Path::new(path).join("README.md").is_file(), "real checkout at {path}");
    let listed = git(Path::new(path), &["rev-parse", "--is-inside-work-tree"]).unwrap();
    assert_eq!(listed, "true");
    assert_eq!(fx.worktree_rows(&task).await, 1);
    let (status, listed) = fx.get(&format!("/api/worktrees?task_session_id={task}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["data"].as_array().unwrap().len(), 1, "{listed}");

    // Second call: clear conflict, nothing new created.
    let (status, conflict) = fx
        .call("POST", &format!("/api/task-sessions/{task}/worktree"), json!({}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert!(conflict.to_string().contains("WORKTREE_ALREADY_EXISTS"), "{conflict}");
    assert_eq!(fx.worktree_rows(&task).await, 1);

    // The running conversation kept its working directory.
    let extra = fx.conversation_extra(&task).await.unwrap();
    assert!(extra.get("worktree_id").is_none(), "{extra}");
}

#[tokio::test]
async fn eager_git_task_still_gets_its_worktree_at_start_and_provision_conflicts() {
    let fx = setup().await;
    let repo = fx.root.join("repo");
    if !init_repo(&repo) {
        eprintln!("git not available; skipping");
        return;
    }
    let task = fx.create_task(&repo, None).await;
    let (status, started) = fx
        .call("POST", &format!("/api/task-sessions/{task}/start"), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert!(
        fx.fanout_group(&task).await.is_some(),
        "eager start creates the fan-out worktree"
    );
    let (status, conflict) = fx
        .call("POST", &format!("/api/task-sessions/{task}/worktree"), json!({}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
}

#[tokio::test]
async fn worktree_provisioned_before_start_is_used_by_the_run() {
    let fx = setup().await;
    let repo = fx.root.join("repo");
    if !init_repo(&repo) {
        eprintln!("git not available; skipping");
        return;
    }
    let task = fx.create_task(&repo, Some("on_demand")).await;
    let (status, provisioned) = fx
        .call("POST", &format!("/api/task-sessions/{task}/worktree"), json!({}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{provisioned}");
    let wt = provisioned["data"]["worktree"]["id"].as_str().unwrap().to_owned();
    let (status, started) = fx
        .call("POST", &format!("/api/task-sessions/{task}/start"), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(fx.fanout_group(&task).await, None);
    assert_eq!(fx.worktree_rows(&task).await, 1);
    let extra = fx.conversation_extra(&task).await.expect("conversation bound");
    assert_eq!(extra["worktree_id"], wt.as_str(), "{extra}");
}

#[tokio::test]
async fn reads_return_repo_path_and_worktree_mode_before_start() {
    let fx = setup().await;
    let repo = fx.root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let repo_str = repo.to_string_lossy().into_owned();

    let mut ids = Vec::new();
    for (requested, expected) in [
        (None, "eager"),
        (Some("eager"), "eager"),
        (Some("on_demand"), "on_demand"),
        (Some("none"), "none"),
    ] {
        let task = fx.create_task(&repo, requested).await;
        // Unstarted task: GET /api/task-sessions/{id}.
        let (status, got) = fx.get(&format!("/api/task-sessions/{task}")).await;
        assert_eq!(status, StatusCode::OK, "{got}");
        assert_eq!(got["data"]["repo_path"], repo_str.as_str(), "{requested:?}: {got}");
        assert_eq!(got["data"]["worktree_mode"], expected, "{requested:?}: {got}");
        ids.push((task, expected));
    }

    // Task without a repo_path: repo_path omitted, mode still reported.
    let (status, created) = fx
        .call(
            "POST",
            "/api/task-sessions",
            json!({
                "title": "No repo",
                "mode": "agent",
                "objective": "Do it",
                "status": "ready",
                "agent_type": "2d23ff1c",
                "assistant_id": ASSISTANT,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let no_repo = created["data"]["id"].as_str().unwrap().to_owned();
    let (_, got) = fx.get(&format!("/api/task-sessions/{no_repo}")).await;
    assert!(got["data"].get("repo_path").is_none(), "{got}");
    assert_eq!(got["data"]["worktree_mode"], "eager", "{got}");

    // Board list items carry the same fields.
    let (status, board) = fx.get("/api/task-sessions/board").await;
    assert_eq!(status, StatusCode::OK, "{board}");
    let items: Vec<&Value> = board["data"]["columns"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|column| column["items"].as_array().unwrap().iter())
        .collect();
    for (task, expected) in &ids {
        let item = items
            .iter()
            .find(|item| item["id"] == task.as_str())
            .unwrap_or_else(|| panic!("board item {task} missing: {board}"));
        assert_eq!(item["repo_path"], repo_str.as_str(), "{item}");
        assert_eq!(item["worktree_mode"], *expected, "{item}");
    }
    let item = items.iter().find(|item| item["id"] == no_repo.as_str()).unwrap();
    assert!(item.get("repo_path").is_none(), "{item}");
    assert_eq!(item["worktree_mode"], "eager", "{item}");
}
