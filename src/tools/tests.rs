use crate::security::{FileSecurity, FileSecurityManager};
use crate::tools::create_directory::create_directory;
use crate::tools::delete_file::delete_file;
use crate::tools::edit_file::edit_file;
use crate::tools::glob::glob_files;
use crate::tools::list_directory::list_directory;
use crate::tools::multi_read_files::multi_read_files;
use crate::tools::read_file::read_file;
use crate::tools::search_in_files::search_in_files;
use crate::tools::types::ToolCall;
use crate::tools::write_file::write_file;
use serde_json::json;
use tempfile::TempDir;

fn make_call(name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: "test-id".to_string(),
        name: name.to_string(),
        arguments,
    }
}

fn temp_dir() -> TempDir {
    let current_dir = std::env::current_dir().expect("current dir");
    tempfile::tempdir_in(current_dir).expect("temp dir")
}

fn new_file_security_manager() -> FileSecurityManager {
    FileSecurityManager::new(FileSecurity {
        ask_for_permission: false,
        enabled: true,
        allow_all_session: false,
    })
}

#[tokio::test]
async fn Read_success_and_error() {
    let temp = temp_dir();
    let file_path = temp.path().join("example.txt");
    tokio::fs::write(&file_path, "hello world").await.unwrap();

    let call = make_call("Read", json!({ "path": file_path.to_string_lossy() }));
    let result = read_file(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("File:"));
    assert!(result.content.contains("hello world"));

    let missing_path = temp.path().join("missing.txt");
    let call = make_call(
        "Read",
        json!({ "path": missing_path.to_string_lossy() }),
    );
    let result = read_file(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Error opening file"));
}

#[tokio::test]
async fn MultiRead_reads_multiple_files_successfully() {
    let temp = temp_dir();
    let file1 = temp.path().join("file1.txt");
    let file2 = temp.path().join("file2.txt");
    let file3 = temp.path().join("file3.txt");

    tokio::fs::write(&file1, "content of file 1")
        .await
        .unwrap();
    tokio::fs::write(&file2, "content of file 2")
        .await
        .unwrap();
    tokio::fs::write(&file3, "content of file 3")
        .await
        .unwrap();

    let call = make_call(
        "MultiRead",
        json!({
            "paths": [
                file1.to_string_lossy(),
                file2.to_string_lossy(),
                file3.to_string_lossy()
            ]
        }),
    );
    let result = multi_read_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Successfully read 3 file(s)"));
    assert!(result.content.contains("content of file 1"));
    assert!(result.content.contains("content of file 2"));
    assert!(result.content.contains("content of file 3"));
    assert!(result.content.contains("=== File:"));
}

#[tokio::test]
async fn MultiRead_handles_single_file() {
    let temp = temp_dir();
    let file = temp.path().join("single.txt");
    tokio::fs::write(&file, "single file content")
        .await
        .unwrap();

    let call = make_call(
        "MultiRead",
        json!({
            "paths": [file.to_string_lossy()]
        }),
    );
    let result = multi_read_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Successfully read 1 file(s)"));
    assert!(result.content.contains("single file content"));
}

#[tokio::test]
async fn MultiRead_handles_missing_files() {
    let temp = temp_dir();
    let missing1 = temp.path().join("missing1.txt");
    let missing2 = temp.path().join("missing2.txt");

    let call = make_call(
        "MultiRead",
        json!({
            "paths": [
                missing1.to_string_lossy(),
                missing2.to_string_lossy()
            ]
        }),
    );
    let result = multi_read_files(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Errors (2)"));
    assert!(result.content.contains("Error opening file"));
}

#[tokio::test]
async fn MultiRead_handles_partial_success() {
    let temp = temp_dir();
    let existing_file = temp.path().join("exists.txt");
    let missing_file = temp.path().join("missing.txt");

    tokio::fs::write(&existing_file, "I exist!")
        .await
        .unwrap();

    let call = make_call(
        "MultiRead",
        json!({
            "paths": [
                existing_file.to_string_lossy(),
                missing_file.to_string_lossy()
            ]
        }),
    );
    let result = multi_read_files(&call).await.unwrap();
    assert!(!result.is_error); // Not an error because at least one file was read
    assert!(result.content.contains("Successfully read 1 file(s)"));
    assert!(result.content.contains("I exist!"));
    assert!(result.content.contains("Errors (1)"));
    assert!(result.content.contains("Error opening file"));
}

#[tokio::test]
async fn MultiRead_handles_empty_paths_array() {
    let call = make_call("MultiRead", json!({ "paths": [] }));
    let result = multi_read_files(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("No paths provided"));
}

#[tokio::test]
async fn MultiRead_handles_invalid_paths_argument() {
    let call = make_call("MultiRead", json!({ "paths": "not-an-array" }));
    let result = multi_read_files(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result
        .content
        .contains("Invalid paths argument: expected an array of strings"));
}

#[tokio::test]
async fn MultiRead_handles_unicode_content() {
    let temp = temp_dir();
    let file1 = temp.path().join("unicode1.txt");
    let file2 = temp.path().join("unicode2.txt");

    tokio::fs::write(&file1, "Hello 世界 🌍")
        .await
        .unwrap();
    tokio::fs::write(&file2, "Привет мир 🚀")
        .await
        .unwrap();

    let call = make_call(
        "MultiRead",
        json!({
            "paths": [
                file1.to_string_lossy(),
                file2.to_string_lossy()
            ]
        }),
    );
    let result = multi_read_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Hello 世界 🌍"));
    assert!(result.content.contains("Привет мир 🚀"));
}

#[tokio::test]
async fn MultiRead_handles_empty_files() {
    let temp = temp_dir();
    let empty1 = temp.path().join("empty1.txt");
    let empty2 = temp.path().join("empty2.txt");

    tokio::fs::write(&empty1, "").await.unwrap();
    tokio::fs::write(&empty2, "").await.unwrap();

    let call = make_call(
        "MultiRead",
        json!({
            "paths": [
                empty1.to_string_lossy(),
                empty2.to_string_lossy()
            ]
        }),
    );
    let result = multi_read_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Successfully read 2 file(s)"));
}

#[tokio::test]
async fn MultiRead_handles_large_number_of_files() {
    let temp = temp_dir();
    let mut paths = Vec::new();

    // Create 10 files
    for i in 0..10 {
        let file = temp.path().join(format!("file{}.txt", i));
        tokio::fs::write(&file, format!("Content {}", i))
            .await
            .unwrap();
        paths.push(file.to_string_lossy().to_string());
    }

    let call = make_call(
        "MultiRead",
        json!({
            "paths": paths
        }),
    );
    let result = multi_read_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Successfully read 10 file(s)"));
    for i in 0..10 {
        assert!(result.content.contains(&format!("Content {}", i)));
    }
}

#[tokio::test]
async fn MultiRead_separates_files_with_clear_markers() {
    let temp = temp_dir();
    let file1 = temp.path().join("first.txt");
    let file2 = temp.path().join("second.txt");

    tokio::fs::write(&file1, "First file").await.unwrap();
    tokio::fs::write(&file2, "Second file").await.unwrap();

    let call = make_call(
        "MultiRead",
        json!({
            "paths": [
                file1.to_string_lossy(),
                file2.to_string_lossy()
            ]
        }),
    );
    let result = multi_read_files(&call).await.unwrap();
    assert!(!result.is_error);

    // Check that files are separated with clear markers
    let separator_count = result.content.matches("=== File:").count();
    assert_eq!(separator_count, 2);
}

#[tokio::test]
async fn Write_success_and_error() {
    let temp = temp_dir();
    let file_path = temp.path().join("output.txt");
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Write",
        json!({
            "path": file_path.to_string_lossy(),
            "content": "file contents",
        }),
    );
    let result = write_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Successfully wrote to file"));
    let contents = tokio::fs::read_to_string(&file_path).await.unwrap();
    assert_eq!(contents, "file contents");

    let mut file_security_manager = new_file_security_manager();
    let call = make_call(
        "Write",
        json!({
            "path": temp.path().to_string_lossy(),
            "content": "should fail",
        }),
    );
    let result = write_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Error writing to file"));
}

#[tokio::test]
async fn file_editing_commands_reject_out_of_project_paths() {
    let mut file_security_manager = new_file_security_manager();
    let call = make_call(
        "Write",
        json!({
            "path": "../outside.txt",
            "content": "blocked",
        }),
    );
    let result = write_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for Write"));

    let mut file_security_manager = new_file_security_manager();
    let call = make_call("create_directory", json!({ "path": "../outside-dir" }));
    let result = create_directory(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for create_directory"));

    let mut file_security_manager = new_file_security_manager();
    let call = make_call("delete_file", json!({ "path": "../outside-delete" }));
    let result = delete_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for delete_file"));

    let mut file_security_manager = new_file_security_manager();
    let call = make_call(
        "Edit",
        json!({
            "path": "../outside-edit.txt",
            "old_text": "old",
            "new_text": "new",
        }),
    );
    let result = edit_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for Edit"));
}

#[tokio::test]
async fn file_editing_commands_reject_absolute_outside_paths() {
    let outside_path = std::env::temp_dir().join("flexorama-outside.txt");
    let outside_dir = std::env::temp_dir().join("flexorama-outside-dir");

    let mut file_security_manager = new_file_security_manager();
    let call = make_call(
        "Write",
        json!({
            "path": outside_path.to_string_lossy(),
            "content": "blocked",
        }),
    );
    let result = write_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for Write"));

    let mut file_security_manager = new_file_security_manager();
    let call = make_call(
        "create_directory",
        json!({ "path": outside_dir.to_string_lossy() }),
    );
    let result = create_directory(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for create_directory"));

    let mut file_security_manager = new_file_security_manager();
    let call = make_call(
        "delete_file",
        json!({ "path": outside_path.to_string_lossy() }),
    );
    let result = delete_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for delete_file"));

    let mut file_security_manager = new_file_security_manager();
    let call = make_call(
        "Edit",
        json!({
            "path": outside_path.to_string_lossy(),
            "old_text": "old",
            "new_text": "new",
        }),
    );
    let result = edit_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for Edit"));
}

#[tokio::test]
async fn create_directory_success_and_error() {
    let temp = temp_dir();
    let dir_path = temp.path().join("nested");
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "create_directory",
        json!({ "path": dir_path.to_string_lossy() }),
    );
    let result = create_directory(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(!result.is_error);
    assert!(dir_path.is_dir());

    let file_path = temp.path().join("occupied");
    tokio::fs::write(&file_path, "data").await.unwrap();
    let mut file_security_manager = new_file_security_manager();
    let call = make_call(
        "create_directory",
        json!({ "path": file_path.to_string_lossy() }),
    );
    let result = create_directory(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Error creating directory"));
}

#[tokio::test]
async fn delete_file_success_and_error() {
    let temp = temp_dir();
    let file_path = temp.path().join("delete-me.txt");
    tokio::fs::write(&file_path, "remove").await.unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "delete_file",
        json!({ "path": file_path.to_string_lossy() }),
    );
    let result = delete_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(!result.is_error);
    assert!(!file_path.exists());

    let missing_path = temp.path().join("missing.txt");
    let mut file_security_manager = new_file_security_manager();
    let call = make_call(
        "delete_file",
        json!({ "path": missing_path.to_string_lossy() }),
    );
    let result = delete_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Error accessing path"));
}

#[tokio::test]
async fn list_directory_formatting_and_error() {
    let temp = temp_dir();
    let subdir_path = temp.path().join("subdir");
    tokio::fs::create_dir_all(&subdir_path).await.unwrap();
    let file_path = temp.path().join("notes.txt");
    tokio::fs::write(&file_path, "abc").await.unwrap();

    let call = make_call(
        "list_directory",
        json!({ "path": temp.path().to_string_lossy() }),
    );
    let result = list_directory(&call).await.unwrap();
    assert!(!result.is_error);
    let expected_header = format!("Contents of '{}':", temp.path().display());
    assert!(result.content.contains(&expected_header));
    assert!(result.content.contains("📁 subdir/"));
    assert!(result.content.contains("📄 notes.txt (3 bytes)"));

    let missing_path = temp.path().join("missing-dir");
    let call = make_call(
        "list_directory",
        json!({ "path": missing_path.to_string_lossy() }),
    );
    let result = list_directory(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Error reading directory"));
}

#[tokio::test]
async fn glob_and_search_in_files_match_expected_entries() {
    let temp = temp_dir();
    let subdir_path = temp.path().join("sub");
    tokio::fs::create_dir_all(&subdir_path).await.unwrap();

    let alpha_path = temp.path().join("alpha.txt");
    let beta_path = temp.path().join("beta.log");
    let gamma_path = subdir_path.join("gamma.txt");
    tokio::fs::write(&alpha_path, "needle one").await.unwrap();
    tokio::fs::write(&beta_path, "no match").await.unwrap();
    tokio::fs::write(&gamma_path, "needle two").await.unwrap();

    let call = make_call(
        "glob",
        json!({
            "pattern": "*.txt",
            "base_path": temp.path().to_string_lossy(),
        }),
    );
    let result = glob_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Files matching pattern '*.txt'"));
    assert!(result
        .content
        .contains(alpha_path.to_string_lossy().as_ref()));
    assert!(!result
        .content
        .contains(beta_path.to_string_lossy().as_ref()));

    let call = make_call(
        "search_in_files",
        json!({
            "path": temp.path().to_string_lossy(),
            "query": "needle",
        }),
    );
    let result = search_in_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Found 2 matches for 'needle'"));
    assert!(result
        .content
        .contains(alpha_path.to_string_lossy().as_ref()));
    assert!(result
        .content
        .contains(gamma_path.to_string_lossy().as_ref()));
}

// ==================== Additional Read tests ====================

#[tokio::test]
async fn Read_handles_binary_content() {
    let temp = temp_dir();
    let file_path = temp.path().join("binary.dat");
    let binary_data = vec![0u8, 1, 2, 255, 128, 64];
    tokio::fs::write(&file_path, &binary_data).await.unwrap();

    let call = make_call("Read", json!({ "path": file_path.to_string_lossy() }));
    let result = read_file(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("File:"));
}

#[tokio::test]
async fn Read_handles_empty_file() {
    let temp = temp_dir();
    let file_path = temp.path().join("empty.txt");
    tokio::fs::write(&file_path, "").await.unwrap();

    let call = make_call("Read", json!({ "path": file_path.to_string_lossy() }));
    let result = read_file(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("File:"));
}

#[tokio::test]
async fn Read_handles_large_file() {
    let temp = temp_dir();
    let file_path = temp.path().join("large.txt");
    let large_content = "x".repeat(100_000);
    tokio::fs::write(&file_path, &large_content).await.unwrap();

    let call = make_call("Read", json!({ "path": file_path.to_string_lossy() }));
    let result = read_file(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("File:"));
    assert!(result.content.contains(&large_content));
}

#[tokio::test]
async fn Read_handles_unicode_content() {
    let temp = temp_dir();
    let file_path = temp.path().join("unicode.txt");
    let unicode_content = "Hello 世界 🌍 Привет";
    tokio::fs::write(&file_path, unicode_content).await.unwrap();

    let call = make_call("Read", json!({ "path": file_path.to_string_lossy() }));
    let result = read_file(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains(unicode_content));
}

#[tokio::test]
async fn Read_rejects_parent_traversal() {
    let call = make_call("Read", json!({ "path": "../outside.txt" }));
    let result = read_file(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path"));
    assert!(result.content.contains("Path traversal"));
}

#[tokio::test]
async fn Read_rejects_absolute_outside_project() {
    let outside_path = std::env::temp_dir().join("flexorama-outside.txt");
    let call = make_call(
        "Read",
        json!({ "path": outside_path.to_string_lossy() }),
    );
    let result = read_file(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path"));
}

#[tokio::test]
async fn glob_rejects_parent_traversal() {
    let call = make_call(
        "glob",
        json!({
            "pattern": "*.txt",
            "base_path": "../outside",
        }),
    );
    let result = glob_files(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid base_path for glob"));
    assert!(result.content.contains("Path traversal"));
}

#[tokio::test]
async fn glob_rejects_absolute_outside_project() {
    let outside_path = std::env::temp_dir().join("flexorama-glob-outside");
    let call = make_call(
        "glob",
        json!({
            "pattern": "*.txt",
            "base_path": outside_path.to_string_lossy(),
        }),
    );
    let result = glob_files(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid base_path for glob"));
}

#[tokio::test]
async fn search_in_files_rejects_parent_traversal() {
    let call = make_call(
        "search_in_files",
        json!({
            "path": "../outside",
            "query": "needle",
        }),
    );
    let result = search_in_files(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for search_in_files"));
    assert!(result.content.contains("Path traversal"));
}

#[tokio::test]
async fn search_in_files_rejects_absolute_outside_project() {
    let outside_path = std::env::temp_dir().join("flexorama-search-outside");
    let call = make_call(
        "search_in_files",
        json!({
            "path": outside_path.to_string_lossy(),
            "query": "needle",
        }),
    );
    let result = search_in_files(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for search_in_files"));
}

#[tokio::test]
async fn list_directory_rejects_parent_traversal() {
    let call = make_call("list_directory", json!({ "path": "../outside" }));
    let result = list_directory(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for list_directory"));
    assert!(result.content.contains("Path traversal"));
}

#[tokio::test]
async fn list_directory_rejects_absolute_outside_project() {
    let outside_path = std::env::temp_dir().join("flexorama-list-outside");
    let call = make_call(
        "list_directory",
        json!({ "path": outside_path.to_string_lossy() }),
    );
    let result = list_directory(&call).await.unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Invalid path for list_directory"));
}

// ==================== Additional Write tests ====================

#[tokio::test]
async fn Write_overwrites_existing_file() {
    let temp = temp_dir();
    let file_path = temp.path().join("overwrite.txt");
    tokio::fs::write(&file_path, "original").await.unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Write",
        json!({
            "path": file_path.to_string_lossy(),
            "content": "new content",
        }),
    );
    let result = write_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(!result.is_error);

    let contents = tokio::fs::read_to_string(&file_path).await.unwrap();
    assert_eq!(contents, "new content");
}

#[tokio::test]
async fn Write_creates_parent_directories() {
    let temp = temp_dir();
    let nested_path = temp.path().join("a").join("b").join("c").join("file.txt");
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Write",
        json!({
            "path": nested_path.to_string_lossy(),
            "content": "nested content",
        }),
    );
    let result = write_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(!result.is_error);
    assert!(nested_path.exists());

    let contents = tokio::fs::read_to_string(&nested_path).await.unwrap();
    assert_eq!(contents, "nested content");
}

#[tokio::test]
async fn Write_handles_empty_content() {
    let temp = temp_dir();
    let file_path = temp.path().join("empty.txt");
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Write",
        json!({
            "path": file_path.to_string_lossy(),
            "content": "",
        }),
    );
    let result = write_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(!result.is_error);

    let contents = tokio::fs::read_to_string(&file_path).await.unwrap();
    assert_eq!(contents, "");
}

#[tokio::test]
async fn Write_handles_unicode_content() {
    let temp = temp_dir();
    let file_path = temp.path().join("unicode.txt");
    let unicode_content = "Hello 世界 🌍 Привет";
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Write",
        json!({
            "path": file_path.to_string_lossy(),
            "content": unicode_content,
        }),
    );
    let result = write_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(!result.is_error);

    let contents = tokio::fs::read_to_string(&file_path).await.unwrap();
    assert_eq!(contents, unicode_content);
}

// ==================== Additional Edit tests ====================

#[tokio::test]
async fn Edit_handles_nonexistent_file() {
    let temp = temp_dir();
    let missing_path = temp.path().join("missing.txt");
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Edit",
        json!({
            "path": missing_path.to_string_lossy(),
            "old_text": "foo",
            "new_text": "bar",
        }),
    );
    let result = edit_file(&call, &mut file_security_manager, true)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Error reading file"));
}

#[tokio::test]
async fn Edit_replaces_whole_file_match() {
    let temp = temp_dir();
    let file_path = temp.path().join("multi.txt");
    tokio::fs::write(&file_path, "foo bar foo baz foo")
        .await
        .unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Edit",
        json!({
            "path": file_path.to_string_lossy(),
            "old_text": "foo bar foo baz foo",
            "new_text": "replaced",
        }),
    );
    let result = edit_file(&call, &mut file_security_manager, true)
        .await
        .unwrap();
    assert!(!result.is_error);

    let contents = tokio::fs::read_to_string(&file_path).await.unwrap();
    assert_eq!(contents, "replaced");
}

#[tokio::test]
async fn Edit_rejects_ambiguous_match_without_replace_all() {
    let temp = temp_dir();
    let file_path = temp.path().join("ambiguous.txt");
    tokio::fs::write(&file_path, "foo bar foo baz foo")
        .await
        .unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Edit",
        json!({
            "path": file_path.to_string_lossy(),
            "old_text": "foo",
            "new_text": "qux",
        }),
    );
    let result = edit_file(&call, &mut file_security_manager, true)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("matches 3 locations"));

    let contents = tokio::fs::read_to_string(&file_path).await.unwrap();
    assert_eq!(contents, "foo bar foo baz foo");
}

#[tokio::test]
async fn Edit_replace_all_replaces_every_occurrence() {
    let temp = temp_dir();
    let file_path = temp.path().join("replace_all.txt");
    tokio::fs::write(&file_path, "foo bar foo baz foo")
        .await
        .unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Edit",
        json!({
            "path": file_path.to_string_lossy(),
            "old_text": "foo",
            "new_text": "qux",
            "replace_all": true,
        }),
    );
    let result = edit_file(&call, &mut file_security_manager, true)
        .await
        .unwrap();
    assert!(!result.is_error);

    let contents = tokio::fs::read_to_string(&file_path).await.unwrap();
    assert_eq!(contents, "qux bar qux baz qux");
}

#[tokio::test]
async fn Edit_rejects_empty_old_text() {
    let temp = temp_dir();
    let file_path = temp.path().join("empty_old.txt");
    tokio::fs::write(&file_path, "content").await.unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Edit",
        json!({
            "path": file_path.to_string_lossy(),
            "old_text": "",
            "new_text": "x",
        }),
    );
    let result = edit_file(&call, &mut file_security_manager, true)
        .await
        .unwrap();
    assert!(result.is_error);
}

#[tokio::test]
async fn Edit_handles_empty_file() {
    let temp = temp_dir();
    let file_path = temp.path().join("empty.txt");
    tokio::fs::write(&file_path, "").await.unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Edit",
        json!({
            "path": file_path.to_string_lossy(),
            "old_text": "nonexistent",
            "new_text": "something",
        }),
    );
    let result = edit_file(&call, &mut file_security_manager, true)
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("Text not found in file"));
}

#[tokio::test]
async fn Edit_preserves_unix_line_endings() {
    let temp = temp_dir();
    let file_path = temp.path().join("unix.txt");
    tokio::fs::write(&file_path, "line1\nline2\nline3\n")
        .await
        .unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "Edit",
        json!({
            "path": file_path.to_string_lossy(),
            "old_text": "line2",
            "new_text": "replaced",
        }),
    );
    let result = edit_file(&call, &mut file_security_manager, true)
        .await
        .unwrap();
    assert!(!result.is_error);

    let contents = tokio::fs::read_to_string(&file_path).await.unwrap();
    assert_eq!(contents, "line1\nreplaced\nline3\n");
}

// ==================== Additional create_directory tests ====================

#[tokio::test]
async fn create_directory_handles_deeply_nested_path() {
    let temp = temp_dir();
    let deep_path = temp
        .path()
        .join("a")
        .join("b")
        .join("c")
        .join("d")
        .join("e");
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "create_directory",
        json!({ "path": deep_path.to_string_lossy() }),
    );
    let result = create_directory(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(!result.is_error);
    assert!(deep_path.is_dir());
}

#[tokio::test]
async fn create_directory_handles_existing_directory() {
    let temp = temp_dir();
    let dir_path = temp.path().join("existing");
    tokio::fs::create_dir(&dir_path).await.unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call(
        "create_directory",
        json!({ "path": dir_path.to_string_lossy() }),
    );
    let _ = create_directory(&call, &mut file_security_manager, false).await;
    // Creating an existing directory may succeed or fail depending on the implementation
    // The important thing is that it doesn't crash
    assert!(dir_path.is_dir());
}

// ==================== Additional delete_file tests ====================

#[tokio::test]
async fn delete_file_removes_directory() {
    let temp = temp_dir();
    let dir_path = temp.path().join("to-delete");
    tokio::fs::create_dir(&dir_path).await.unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call("delete_file", json!({ "path": dir_path.to_string_lossy() }));
    let result = delete_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    assert!(!result.is_error);
    assert!(!dir_path.exists());
}

#[tokio::test]
async fn delete_file_handles_nonempty_directory() {
    let temp = temp_dir();
    let dir_path = temp.path().join("nonempty");
    tokio::fs::create_dir(&dir_path).await.unwrap();
    let file_in_dir = dir_path.join("file.txt");
    tokio::fs::write(&file_in_dir, "content").await.unwrap();
    let mut file_security_manager = new_file_security_manager();

    let call = make_call("delete_file", json!({ "path": dir_path.to_string_lossy() }));
    let result = delete_file(&call, &mut file_security_manager, false)
        .await
        .unwrap();
    // Should succeed as delete_file removes directories recursively
    assert!(!result.is_error);
}

// ==================== Additional list_directory tests ====================

#[tokio::test]
async fn list_directory_handles_empty_directory() {
    let temp = temp_dir();
    let empty_dir = temp.path().join("empty");
    tokio::fs::create_dir(&empty_dir).await.unwrap();

    let call = make_call(
        "list_directory",
        json!({ "path": empty_dir.to_string_lossy() }),
    );
    let result = list_directory(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Contents of"));
}

#[tokio::test]
async fn list_directory_shows_multiple_files() {
    let temp = temp_dir();
    tokio::fs::write(temp.path().join("file1.txt"), "a")
        .await
        .unwrap();
    tokio::fs::write(temp.path().join("file2.txt"), "b")
        .await
        .unwrap();
    tokio::fs::write(temp.path().join("file3.txt"), "c")
        .await
        .unwrap();

    let call = make_call(
        "list_directory",
        json!({ "path": temp.path().to_string_lossy() }),
    );
    let result = list_directory(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("file1.txt"));
    assert!(result.content.contains("file2.txt"));
    assert!(result.content.contains("file3.txt"));
}

#[tokio::test]
async fn list_directory_distinguishes_files_and_directories() {
    let temp = temp_dir();
    let subdir = temp.path().join("subdir");
    tokio::fs::create_dir(&subdir).await.unwrap();
    tokio::fs::write(temp.path().join("file.txt"), "data")
        .await
        .unwrap();

    let call = make_call(
        "list_directory",
        json!({ "path": temp.path().to_string_lossy() }),
    );
    let result = list_directory(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("📁 subdir/"));
    assert!(result.content.contains("📄 file.txt"));
}

// ==================== Additional glob tests ====================

#[tokio::test]
async fn glob_handles_no_matches() {
    let temp = temp_dir();
    tokio::fs::write(temp.path().join("file.txt"), "data")
        .await
        .unwrap();

    let call = make_call(
        "glob",
        json!({
            "pattern": "*.rs",
            "base_path": temp.path().to_string_lossy(),
        }),
    );
    let result = glob_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result
        .content
        .contains("No files found matching the pattern"));
}

#[tokio::test]
async fn glob_handles_recursive_pattern() {
    let temp = temp_dir();
    let subdir = temp.path().join("subdir");
    tokio::fs::create_dir(&subdir).await.unwrap();
    tokio::fs::write(temp.path().join("root.txt"), "a")
        .await
        .unwrap();
    tokio::fs::write(subdir.join("nested.txt"), "b")
        .await
        .unwrap();

    let call = make_call(
        "glob",
        json!({
            "pattern": "**/*.txt",
            "base_path": temp.path().to_string_lossy(),
        }),
    );
    let result = glob_files(&call).await.unwrap();
    assert!(!result.is_error);
    // Should find files matching the pattern
    assert!(result.content.contains("Files matching pattern"));
}

#[tokio::test]
async fn glob_matches_specific_extension() {
    let temp = temp_dir();
    tokio::fs::write(temp.path().join("file1.txt"), "a")
        .await
        .unwrap();
    tokio::fs::write(temp.path().join("file2.txt"), "b")
        .await
        .unwrap();
    tokio::fs::write(temp.path().join("file3.md"), "c")
        .await
        .unwrap();

    let call = make_call(
        "glob",
        json!({
            "pattern": "*.txt",
            "base_path": temp.path().to_string_lossy(),
        }),
    );
    let result = glob_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("file1.txt"));
    assert!(result.content.contains("file2.txt"));
    assert!(!result.content.contains("file3.md"));
}

#[tokio::test]
async fn glob_uses_default_base_path() {
    let call = make_call("glob", json!({ "pattern": "*.nonexistent" }));
    let result = glob_files(&call).await.unwrap();
    // Should not error, just return no matches
    assert!(!result.is_error);
}

// ==================== Additional search_in_files tests ====================

#[tokio::test]
async fn search_in_files_finds_no_matches() {
    let temp = temp_dir();
    tokio::fs::write(temp.path().join("file.txt"), "hello world")
        .await
        .unwrap();

    let call = make_call(
        "search_in_files",
        json!({
            "path": temp.path().to_string_lossy(),
            "query": "nonexistent",
        }),
    );
    let result = search_in_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("No matches for 'nonexistent'"));
}

#[tokio::test]
async fn search_in_files_finds_multiple_matches_in_file() {
    let temp = temp_dir();
    let content = "foo\nbar\nfoo\nbaz\nfoo\n";
    tokio::fs::write(temp.path().join("file.txt"), content)
        .await
        .unwrap();

    let call = make_call(
        "search_in_files",
        json!({
            "path": temp.path().to_string_lossy(),
            "query": "foo",
        }),
    );
    let result = search_in_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Found 3 matches"));
}

#[tokio::test]
async fn search_in_files_searches_recursively() {
    let temp = temp_dir();
    let subdir = temp.path().join("subdir");
    tokio::fs::create_dir(&subdir).await.unwrap();
    tokio::fs::write(temp.path().join("root.txt"), "needle")
        .await
        .unwrap();
    tokio::fs::write(subdir.join("nested.txt"), "needle")
        .await
        .unwrap();

    let call = make_call(
        "search_in_files",
        json!({
            "path": temp.path().to_string_lossy(),
            "query": "needle",
        }),
    );
    let result = search_in_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("Found 2 matches"));
}

#[tokio::test]
async fn search_in_files_skips_git_directory() {
    let temp = temp_dir();
    let git_dir = temp.path().join(".git");
    tokio::fs::create_dir(&git_dir).await.unwrap();
    tokio::fs::write(git_dir.join("config"), "needle")
        .await
        .unwrap();
    tokio::fs::write(temp.path().join("readme.txt"), "other")
        .await
        .unwrap();

    let call = make_call(
        "search_in_files",
        json!({
            "path": temp.path().to_string_lossy(),
            "query": "needle",
        }),
    );
    let result = search_in_files(&call).await.unwrap();
    assert!(!result.is_error);
    // Should not find "needle" in .git directory
    assert!(result.content.contains("No matches for 'needle'"));
}

#[tokio::test]
async fn search_in_files_handles_empty_file() {
    let temp = temp_dir();
    tokio::fs::write(temp.path().join("empty.txt"), "")
        .await
        .unwrap();

    let call = make_call(
        "search_in_files",
        json!({
            "path": temp.path().to_string_lossy(),
            "query": "anything",
        }),
    );
    let result = search_in_files(&call).await.unwrap();
    assert!(!result.is_error);
    assert!(result.content.contains("No matches"));
}

#[tokio::test]
async fn search_in_files_uses_default_path() {
    let call = make_call(
        "search_in_files",
        json!({
            "query": "nonexistent_search_term_12345",
        }),
    );
    let result = search_in_files(&call).await.unwrap();
    // Should use current directory as default
    assert!(!result.is_error);
}

use crate::security::{BashSecurity, BashSecurityManager};
use crate::tools::bash::bash;

fn deny_file_permissions() -> FileSecurityManager {
    let mut manager = FileSecurityManager::new(FileSecurity {
        ask_for_permission: true,
        enabled: true,
        allow_all_session: false,
    });
    manager.set_permission_handler(Some(std::sync::Arc::new(
        move |_prompt| Box::pin(async move { Some(2) }),
    )));
    manager
}

fn require_bash_permissions() -> BashSecurityManager {
    let security = BashSecurity {
        allowed_commands: Default::default(),
        denied_commands: Default::default(),
        ask_for_permission: true,
        enabled: true,
    };
    BashSecurityManager::new(security)
}

fn deny_bash_handler() -> crate::security::PermissionHandler {
    use crate::security::PermissionPrompt;
    // Selection 3 is "deny" for commands with parameters (2 is the wildcard allow)
    std::sync::Arc::new(move |_prompt: PermissionPrompt| Box::pin(async move { Some(3) }))
}

#[tokio::test]
async fn delete_file_removes_directories_recursively() {
    let temp = temp_dir();
    let dir_path = temp.path().join("tree/inner");
    tokio::fs::create_dir_all(&dir_path).await.unwrap();
    tokio::fs::write(dir_path.join("leaf.txt"), "data").await.unwrap();

    let mut manager = new_file_security_manager();
    let call = make_call("delete_file", json!({ "path": dir_path.to_string_lossy() }));
    let result = delete_file(&call, &mut manager, false).await.unwrap();

    assert!(!result.is_error);
    assert!(result.content.contains("Successfully deleted directory"));
    assert!(!dir_path.exists());
}

#[tokio::test]
async fn delete_file_reports_missing_paths() {
    let temp = temp_dir();
    let missing = temp.path().join("ghost.txt");

    let mut manager = new_file_security_manager();
    let call = make_call("delete_file", json!({ "path": missing.to_string_lossy() }));
    let result = delete_file(&call, &mut manager, false).await.unwrap();

    assert!(result.is_error);
    assert!(result.content.contains("Error accessing path"));
}

#[tokio::test]
async fn delete_file_denied_by_permission_prompt_keeps_file() {
    let temp = temp_dir();
    let file_path = temp.path().join("protected.txt");
    tokio::fs::write(&file_path, "keep me").await.unwrap();

    let mut manager = deny_file_permissions();
    let call = make_call("delete_file", json!({ "path": file_path.to_string_lossy() }));
    let result = delete_file(&call, &mut manager, false).await.unwrap();

    assert!(result.is_error);
    assert!(result.content.contains("Permission denied"));
    assert!(file_path.exists(), "denied delete must not remove the file");
}

#[tokio::test]
async fn write_file_yolo_mode_bypasses_permission_prompt() {
    let temp = temp_dir();
    let file_path = temp.path().join("yolo.txt");

    let mut manager = FileSecurityManager::new(FileSecurity {
        ask_for_permission: true,
        enabled: true,
        allow_all_session: false,
    });
    let call = make_call(
        "Write",
        json!({ "path": file_path.to_string_lossy(), "content": "written" }),
    );
    let result = write_file(&call, &mut manager, true).await.unwrap();

    assert!(!result.is_error);
    assert_eq!(tokio::fs::read_to_string(&file_path).await.unwrap(), "written");
}

#[tokio::test]
async fn write_file_denied_by_permission_prompt() {
    let temp = temp_dir();
    let file_path = temp.path().join("denied.txt");

    let mut manager = deny_file_permissions();
    let call = make_call(
        "Write",
        json!({ "path": file_path.to_string_lossy(), "content": "nope" }),
    );
    let result = write_file(&call, &mut manager, false).await.unwrap();

    assert!(result.is_error);
    assert!(result.content.contains("Permission denied"));
    assert!(!file_path.exists());
}

#[tokio::test]
async fn create_directory_creates_nested_paths_and_reports_existing() {
    let temp = temp_dir();
    let nested = temp.path().join("level1/level2/level3");

    let mut manager = new_file_security_manager();
    let call = make_call("create_directory", json!({ "path": nested.to_string_lossy() }));
    let result = create_directory(&call, &mut manager, false).await.unwrap();
    assert!(!result.is_error);
    assert!(nested.is_dir());

    // Creating again is idempotent
    let result = create_directory(&call, &mut manager, false).await.unwrap();
    assert!(!result.is_error);
}

#[tokio::test]
async fn create_directory_denied_by_permission_prompt() {
    let temp = temp_dir();
    let target = temp.path().join("denied-dir");

    let mut manager = deny_file_permissions();
    let call = make_call("create_directory", json!({ "path": target.to_string_lossy() }));
    let result = create_directory(&call, &mut manager, false).await.unwrap();

    assert!(result.is_error);
    assert!(result.content.contains("Permission denied"));
    assert!(!target.exists());
}

#[tokio::test]
async fn bash_denied_command_is_blocked_by_security_policy() {
    let mut security = BashSecurity {
        allowed_commands: Default::default(),
        denied_commands: ["echo".to_string()].into_iter().collect(),
        ask_for_permission: false,
        enabled: true,
    };
    security.allowed_commands.insert("echo *".to_string());
    let mut manager = BashSecurityManager::new(security);

    let call = make_call("Bash", json!({ "command": "echo blocked" }));
    let result = bash(&call, &mut manager, false).await.unwrap();

    assert!(result.is_error);
    assert!(result.content.contains("not allowed by security policy"));
}

#[tokio::test]
async fn bash_yolo_mode_skips_security_checks() {
    let mut manager = require_bash_permissions();

    let call = make_call("Bash", json!({ "command": "echo free" }));
    let result = bash(&call, &mut manager, true).await.unwrap();

    assert!(!result.is_error);
    assert!(result.content.contains("free"));
}

#[tokio::test]
async fn bash_requires_permission_prompt_and_denies_on_rejection() {
    let mut manager = require_bash_permissions();
    manager.set_permission_handler(Some(deny_bash_handler()));

    let call = make_call("Bash", json!({ "command": "echo never" }));
    let result = bash(&call, &mut manager, false).await.unwrap();

    assert!(result.is_error);
    assert!(result.content.contains("Permission denied"));
}

#[tokio::test]
async fn bash_allow_with_allowlist_persists_and_notes_update() {
    let mut manager = require_bash_permissions();
    // Selection 1 = allow and add to allowlist
    manager.set_permission_handler(Some(std::sync::Arc::new(
        move |_prompt| Box::pin(async move { Some(1) }),
    )));

    let call = make_call("Bash", json!({ "command": "echo saved" }));
    let result = bash(&call, &mut manager, false).await.unwrap();

    assert!(!result.is_error);
    assert!(result.content.contains("Exit code: 0"));
    assert!(result.content.contains("added to your allowlist"));
    assert!(
        manager.get_security().allowed_commands.contains("echo saved"),
        "command should be persisted to the allowlist"
    );
}

#[tokio::test]
async fn bash_reports_stderr_and_failure_exit_codes() {
    let mut manager = BashSecurityManager::new(BashSecurity {
        allowed_commands: ["echo".to_string(), "false".to_string(), "sh".to_string()]
            .into_iter()
            .collect(),
        denied_commands: Default::default(),
        ask_for_permission: false,
        enabled: true,
    });

    let call = make_call("Bash", json!({ "command": "sh -c 'echo out; echo err >&2; exit 4'" }));
    let result = bash(&call, &mut manager, false).await.unwrap();

    assert!(result.is_error);
    assert!(result.content.contains("Exit code: 4"));
    assert!(result.content.contains("out"));
    assert!(result.content.contains("Stderr:"));
    assert!(result.content.contains("err"));
}
