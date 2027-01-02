include!("../tests/reference_docs.rs");

fn generate_command_reference() -> Result<&'static str, &'static str> {
    let root = repository_root();
    let [(command_path, commands), (configuration_path, configuration)] = generated_documents();
    if std::env::args().nth(1).as_deref() == Some("--all") {
        std::fs::write(root.join(configuration_path), configuration)
            .map_err(|_| "configuration_reference_unwritable")?;
    } else {
        let saved_configuration = std::fs::read_to_string(root.join(configuration_path))
            .map_err(|_| "configuration_reference_unreadable")?;
        check_document(configuration_path, &saved_configuration, &configuration)
            .map_err(|_| "configuration_reference_stale")?;
    }

    std::fs::create_dir_all(root.join("docs/generated"))
        .map_err(|_| "command_reference_directory_unwritable")?;
    std::fs::write(root.join(command_path), commands)
        .map_err(|_| "command_reference_unwritable")?;
    Ok(command_path)
}

fn main() -> std::process::ExitCode {
    let (report, status) = match generate_command_reference() {
        Ok(path) => (
            json!({"schema": "command_reference.v1", "status": "generated", "path": path}),
            std::process::ExitCode::SUCCESS,
        ),
        Err(code) => {
            let next_action = if code.starts_with("configuration_reference_") {
                "Review and explicitly regenerate the tracked configuration reference; then retry."
            } else {
                "Make the generated output directory writable; then retry."
            };
            (
                json!({"schema": "command_reference.v1", "status": "error", "code": code, "retryable": false, "next_action": next_action}),
                std::process::ExitCode::FAILURE,
            )
        }
    };
    let mut stdout = std::io::stdout().lock();
    if serde_json::to_writer(&mut stdout, &report).is_err()
        || std::io::Write::write_all(&mut stdout, b"\n").is_err()
    {
        return std::process::ExitCode::FAILURE;
    }
    status
}
