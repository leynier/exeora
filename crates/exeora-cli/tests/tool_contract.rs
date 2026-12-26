use exeora_cli::{error::ErrorCode, protocol::ToolName, tools::ToolEngine};
use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

async fn call(
    engine: &ToolEngine,
    root: &TempDir,
    tool: ToolName,
    args: serde_json::Value,
) -> serde_json::Value {
    engine
        .execute(root.path(), tool, args, CancellationToken::new())
        .await
        .unwrap()
}

#[tokio::test]
async fn file_tools_follow_the_tool_contract() {
    let root = TempDir::new().unwrap();
    let engine = ToolEngine::new().unwrap();

    let written = call(
        &engine,
        &root,
        ToolName::WriteFile,
        json!({"path": "src/../src/main.txt", "content": "alpha\nbeta\nalpha\n"}),
    )
    .await;
    assert_eq!(
        written,
        json!({"path":"src/main.txt","bytesWritten":17,"created":true})
    );

    let read = call(
        &engine,
        &root,
        ToolName::ReadFile,
        json!({"path": "src/main.txt", "offset": 2, "limit": 1}),
    )
    .await;
    assert_eq!(
        read,
        json!({"path":"src/main.txt","content":"beta","truncated":true,"totalLines":3})
    );

    let grep = call(
        &engine,
        &root,
        ToolName::Grep,
        json!({"pattern": "^alpha$", "glob": "**/*.txt"}),
    )
    .await;
    assert_eq!(grep["matches"].as_array().unwrap().len(), 2);
    assert_eq!(grep["matches"][0]["line"], 1);

    let edited = call(
        &engine,
        &root,
        ToolName::EditFile,
        json!({"path": "src/main.txt", "oldString": "beta", "newString": "gamma"}),
    )
    .await;
    assert_eq!(edited["replacements"], 1);
    assert!(edited["diff"].as_str().unwrap().contains("+gamma"));

    let listed = call(
        &engine,
        &root,
        ToolName::ListFiles,
        json!({"recursive": true}),
    )
    .await;
    assert!(
        listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["path"] == "src/main.txt")
    );
}

#[tokio::test]
async fn a_loose_edit_leaves_the_rest_of_the_file_as_it_was() {
    let root = TempDir::new().unwrap();
    let engine = ToolEngine::new().unwrap();
    let file = root.path().join("notes.md");
    std::fs::write(&file, "half \u{bd}  \nfoo(a)\t\nbar\nkept \u{fb01}  \n").unwrap();

    // The tab after `foo(a)` is not in the request, so only a loose match finds it.
    let edited = call(
        &engine,
        &root,
        ToolName::EditFile,
        json!({"path": "notes.md", "oldString": "foo(a)\nbar", "newString": "baz"}),
    )
    .await;

    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "half \u{bd}  \nbaz\nkept \u{fb01}  \n"
    );
    let diff = edited["diff"].as_str().unwrap();
    assert!(diff.contains("-foo(a)\t\n"), "{diff}");
    assert!(diff.contains(" half \u{bd}  \n"), "{diff}");
}

#[tokio::test]
async fn rejects_escape_invalid_arguments_and_observes_cancellation() {
    let root = TempDir::new().unwrap();
    let engine = ToolEngine::new().unwrap();
    let escape = engine
        .execute(
            root.path(),
            ToolName::ReadFile,
            json!({"path":"../secret"}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(escape.code, ErrorCode::PathEscape);

    let invalid = engine
        .execute(
            root.path(),
            ToolName::ReadFile,
            json!({}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(invalid.code, ErrorCode::InvalidArguments);

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let result = engine
        .execute(root.path(), ToolName::ListFiles, json!({}), cancelled)
        .await
        .unwrap_err();
    assert_eq!(result.code, ErrorCode::Cancelled);
}

#[tokio::test]
async fn command_tools_capture_output_and_time_out() {
    let root = TempDir::new().unwrap();
    let engine = ToolEngine::new().unwrap();
    let output = call(
        &engine,
        &root,
        ToolName::RunCommand,
        json!({"command": if cfg!(windows) { "<nul set /p =exeora& exit 0" } else { "printf exeora" }}),
    )
    .await;
    assert_eq!(output["stdout"], "exeora");
    assert_eq!(output["exitCode"], 0);
    assert_eq!(output["timedOut"], false);

    let timeout = call(
        &engine,
        &root,
        ToolName::RunCommand,
        json!({
            "command": if cfg!(windows) { "ping -n 4 127.0.0.1" } else { "sleep 2" },
            "timeoutMs": 1000,
        }),
    )
    .await;
    assert_eq!(timeout["timedOut"], true);
    assert_eq!(timeout["exitCode"], serde_json::Value::Null);
}

#[tokio::test]
async fn apply_patch_is_all_or_nothing() {
    let root = TempDir::new().unwrap();
    let engine = ToolEngine::new().unwrap();
    std::fs::write(root.path().join("keep.txt"), "keep\n").unwrap();
    std::fs::write(root.path().join("old.txt"), "alpha\n").unwrap();

    let applied = call(
        &engine,
        &root,
        ToolName::ApplyPatch,
        json!({
            "operations": [
                {"op": "create", "path": "new.txt", "content": "created\n"},
                {"op": "update", "path": "old.txt", "oldString": "alpha", "newString": "beta"},
                {"op": "delete", "path": "keep.txt"}
            ]
        }),
    )
    .await;
    assert_eq!(applied["files"].as_array().unwrap().len(), 3);
    assert_eq!(
        std::fs::read_to_string(root.path().join("new.txt")).unwrap(),
        "created\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("old.txt")).unwrap(),
        "beta\n"
    );
    assert!(!root.path().join("keep.txt").exists());

    let refused = engine
        .execute(
            root.path(),
            ToolName::ApplyPatch,
            json!({
                "operations": [
                    {"op": "create", "path": "ghost.txt", "content": "nope\n"},
                    {"op": "update", "path": "old.txt", "oldString": "missing", "newString": "x"}
                ]
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::ToolFailed);
    assert!(!root.path().join("ghost.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.path().join("old.txt")).unwrap(),
        "beta\n"
    );
}

#[tokio::test]
async fn apply_patch_refuses_an_escape_before_writing() {
    let root = TempDir::new().unwrap();
    let engine = ToolEngine::new().unwrap();
    std::fs::write(root.path().join("safe.txt"), "safe\n").unwrap();

    let error = engine
        .execute(
            root.path(),
            ToolName::ApplyPatch,
            json!({
                "operations": [
                    {"op": "update", "path": "safe.txt", "oldString": "safe", "newString": "changed"},
                    {"op": "create", "path": "../outside.txt", "content": "escaped\n"}
                ]
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PathEscape);
    assert_eq!(
        std::fs::read_to_string(root.path().join("safe.txt")).unwrap(),
        "safe\n"
    );
}

#[tokio::test]
async fn a_filtered_listing_is_not_cut_short_by_files_the_glob_skips() {
    let root = TempDir::new().unwrap();
    let engine = ToolEngine::new().unwrap();
    for index in 0..1_100 {
        std::fs::write(root.path().join(format!("{index}.txt")), "").unwrap();
    }
    std::fs::create_dir_all(root.path().join("src/deep")).unwrap();
    for index in 0..5 {
        std::fs::write(root.path().join(format!("src/deep/{index}.rs")), "").unwrap();
    }

    let filtered = call(
        &engine,
        &root,
        ToolName::ListFiles,
        json!({"recursive": true, "glob": "**/*.rs"}),
    )
    .await;
    assert_eq!(filtered["entries"].as_array().unwrap().len(), 5);
    assert_eq!(filtered["truncated"], false);

    let everything = call(
        &engine,
        &root,
        ToolName::ListFiles,
        json!({"recursive": true}),
    )
    .await;
    assert_eq!(everything["entries"].as_array().unwrap().len(), 1_000);
    assert_eq!(everything["truncated"], true);
}
