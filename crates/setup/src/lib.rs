//! The private JSON stdin/stdout setup helper. Port of `client/setup_wizard.py`
//! and the scripts it runs (login, device discovery, bridge configuration).

/// Handle one helper request (the JSON object read from stdin) and return the
/// JSON response object, exactly like `setup_wizard.main()` prints it.
pub fn handle_json(_request: serde_json::Value) -> serde_json::Value {
    todo!("setup agent")
}
