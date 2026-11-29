//! End-to-end test of time-travel replay against a scripted mock model:
//! recording, exact reconstruction, resume from the recorded head, forking
//! with edits, file restore, and replay.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use flexorama::agent::Agent;
use flexorama::config::{Config, Provider};
use flexorama::database::DatabaseManager;
use flexorama::trace::{self, BlockEdit, FileKind, ForkMode, ForkRequest, ReplayStart};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Mock {
    responses: VecDeque<Value>,
    requests: Vec<Value>,
}

type Shared = Arc<Mutex<Mock>>;

async fn messages(State(mock): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    let mut mock = mock.lock().unwrap();
    mock.requests.push(body);
    let content = mock
        .responses
        .pop_front()
        .unwrap_or_else(|| json!([{ "type": "text", "text": "(script exhausted)" }]));
    Json(json!({
        "id": "msg",
        "type": "message",
        "role": "assistant",
        "content": content,
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 11, "output_tokens": 7 }
    }))
}

fn tool_use(id: &str, name: &str, input: Value) -> Value {
    json!([
        { "type": "text", "text": format!("Calling {}", name) },
        { "type": "tool_use", "id": id, "name": name, "input": input }
    ])
}

fn text(t: &str) -> Value {
    json!([{ "type": "text", "text": t }])
}

async fn agent(base_url: &str, db: Arc<DatabaseManager>) -> Agent {
    let config = Config {
        provider: Provider::Anthropic,
        api_key: "test-key".into(),
        base_url: base_url.into(),
        default_model: "mock-model".into(),
        ..Config::default()
    };
    Agent::new(config, "mock-model".into(), true, false).with_database_manager(db)
}

fn no_cancel() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

#[tokio::test]
async fn record_fork_restore_and_replay() {
    let mock: Shared = Arc::new(Mutex::new(Mock::default()));
    let app = Router::new()
        .route("/messages", post(messages))
        .route("/v1/messages", post(messages))
        .with_state(mock.clone());
    let base_url = flexorama::tests_support::spawn_test_server(app).await;

    let db_dir = tempfile::TempDir::new().unwrap();
    let db = Arc::new(
        DatabaseManager::new(db_dir.path().join("t.db"))
            .await
            .unwrap(),
    );

    // File tools only write inside the project, so work under target/.
    let work: PathBuf = std::env::current_dir()
        .unwrap()
        .join("target")
        .join(format!("tt-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&work).unwrap();
    let notes = work.join("notes.txt");
    let notes_arg = notes.to_string_lossy().to_string();

    // --- Record a turn: the model writes a file, then replies. -------------
    mock.lock().unwrap().responses.extend([
        tool_use(
            "call-1",
            "Write",
            json!({ "path": notes_arg, "content": "v1\n" }),
        ),
        text("Wrote the notes."),
    ]);
    let mut a = agent(&base_url, db.clone()).await;
    let conversation = a.start_new_conversation().await.unwrap();
    let reply = a
        .process_message_with_stream("write the notes", None, None, no_cancel())
        .await
        .unwrap();
    assert_eq!(reply, "Wrote the notes.");
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "v1\n");

    let steps = db.trace_list_steps(&conversation).await.unwrap();
    assert_eq!(steps.len(), 2, "one step per model request");
    assert_eq!(steps[0].turn_id, steps[1].turn_id);
    assert_eq!((steps[1].input_tokens, steps[1].output_tokens), (11, 7));

    // The recorded input is exactly what was sent.
    let sent = mock.lock().unwrap().requests.clone();
    for (step, request) in steps.iter().zip(&sent) {
        let recorded = db.load_messages(&step.message_hashes).await.unwrap();
        assert_eq!(
            serde_json::to_value(&recorded).unwrap(),
            request["messages"]
        );
        assert_eq!(
            db.get_blob(step.system_prompt_hash.as_ref().unwrap())
                .await
                .unwrap()
                .as_deref(),
            request["system"].as_str()
        );
    }

    // The Write was recorded against step 0: absent -> text.
    let changes = db.trace_file_changes(&conversation).await.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].step_index, Some(0));
    assert_eq!(changes[0].before_kind, FileKind::Absent);
    assert_eq!(changes[0].after_kind, FileKind::Text);

    // --- Resume uses the exact recorded head. ------------------------------
    let mut resumed = agent(&base_url, db.clone()).await;
    resumed.resume_conversation(&conversation).await.unwrap();
    let snapshot = resumed.snapshot_conversation();
    assert_eq!(snapshot.messages.len(), 4);
    assert_eq!(snapshot.messages[1].content[1].block_type, "tool_use");
    assert_eq!(snapshot.messages[2].content[0].block_type, "tool_result");

    // --- Fork step 0 keeping its response but editing the tool call, and
    //     restore files first. The file goes away, then the replay writes v2.
    let request = ForkRequest {
        mode: ForkMode::Response,
        edits: vec![BlockEdit {
            message_index: 1,
            block_index: 1,
            text: None,
            content: None,
            input: Some(json!({ "path": notes_arg, "content": "v2\n" })),
            is_error: None,
            remove: false,
        }],
        ..Default::default()
    };
    let plan = trace::plan_restore(&db, &conversation, 0).await.unwrap();
    assert_eq!(plan.len(), 1);
    assert!(!plan[0].conflict);

    let (fork, outcomes) = resumed
        .fork_from_step(&steps[0].id, &request, true, false)
        .await
        .unwrap();
    assert!(outcomes.iter().all(|o| o.ok), "{:?}", outcomes);
    assert!(!notes.exists(), "restore removes the file step 0 created");
    assert_eq!(
        resumed.current_conversation_id().as_deref(),
        Some(fork.as_str())
    );

    mock.lock().unwrap().responses.push_back(text("Wrote v2."));
    let reply = resumed
        .continue_conversation(None, None, no_cancel())
        .await
        .unwrap();
    assert_eq!(reply, "Wrote v2.");
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "v2\n");

    let lineage = db.conversation_lineage(&fork).await.unwrap().unwrap();
    assert_eq!(lineage.parent_conversation_id, conversation);
    assert_eq!(lineage.forked_from_step, 0);
    assert_eq!(db.trace_list_steps(&fork).await.unwrap().len(), 1);
    // The original conversation is untouched.
    assert_eq!(db.trace_list_steps(&conversation).await.unwrap().len(), 2);

    // The parent now sees notes.txt as changed outside it.
    let plan = trace::plan_restore(&db, &conversation, 0).await.unwrap();
    assert!(plan[0].conflict);

    // --- Fork step 1 with an edited tool result; replay re-asks the model
    //     with exactly that edit.
    let request = ForkRequest {
        mode: ForkMode::Request,
        edits: vec![BlockEdit {
            message_index: 2,
            block_index: 0,
            text: None,
            content: Some("Error: disk full".into()),
            input: None,
            is_error: Some(true),
            remove: false,
        }],
        ..Default::default()
    };
    let state = trace::build_fork_state(&db, &steps[1].id, &request)
        .await
        .unwrap();
    assert_eq!(trace::replay_start(&state.messages), ReplayStart::AskModel);
    let (_fork2, _) = resumed
        .fork_from_step(&steps[1].id, &request, false, false)
        .await
        .unwrap();
    mock.lock()
        .unwrap()
        .responses
        .push_back(text("Sorry, the disk is full."));
    let reply = resumed
        .continue_conversation(None, None, no_cancel())
        .await
        .unwrap();
    assert_eq!(reply, "Sorry, the disk is full.");
    let last = mock.lock().unwrap().requests.last().cloned().unwrap();
    assert_eq!(
        last["messages"][2]["content"][0]["content"],
        "Error: disk full"
    );
    assert_eq!(last["messages"][2]["content"][0]["is_error"], true);

    // A conversation that ended in a final reply has nothing to replay.
    assert!(resumed
        .continue_conversation(None, None, no_cancel())
        .await
        .is_err());

    // --- CLI: /timeline lists steps; /rewind --retype drops the turn's user
    //     message so a different one can be typed.
    let mut cli = agent(&base_url, db.clone()).await;
    cli.resume_conversation(&conversation).await.unwrap();
    flexorama::time_travel_commands::handle_timeline_command(&cli, &[])
        .await
        .unwrap();
    flexorama::time_travel_commands::handle_timeline_command(&cli, &["1"])
        .await
        .unwrap();
    assert!(
        flexorama::time_travel_commands::handle_timeline_command(&cli, &["99"])
            .await
            .is_err()
    );
    // Retyping the very first message is refused (start a new chat instead).
    assert!(
        flexorama::time_travel_commands::handle_rewind_command(&mut cli, &["1", "--retype"])
            .await
            .is_err()
    );
    assert_eq!(
        cli.current_conversation_id().as_deref(),
        Some(conversation.as_str())
    );
    flexorama::time_travel_commands::handle_rewind_command(&mut cli, &["1"])
        .await
        .unwrap();
    let rewound = cli.current_conversation_id().unwrap();
    assert_ne!(rewound, conversation);
    // Step 1's exact input: user, assistant tool call, tool result.
    let messages = cli.snapshot_conversation().messages;
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[2].content[0].block_type, "tool_result");

    std::fs::remove_dir_all(&work).ok();
}
