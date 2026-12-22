use super::*;

#[tokio::test]
async fn invalid_ids_are_redacted_in_every_position() {
    let factory = Client::new("synthetic-token".to_owned());
    let overflow = (u128::from(u64::MAX) + 1).to_string();
    for invalid in ["0", overflow.as_str(), "invalid-sentinel", ""] {
        for position in 0..3 {
            let mut ids = ["1", "2", "3"];
            ids[position] = invalid;
            let error = match prepare_voice_move(&factory, ids[0], ids[1], ids[2]) {
                Ok(_) => panic!("invalid ID accepted"),
                Err(error) => error,
            };
            assert_eq!(error.code, ErrorCode::Malformed);
            assert_eq!(error.message, "Invalid Discord ID");
            assert_eq!(error.log_reason, "bad_discord_id");
            if !invalid.is_empty() {
                assert!(!format!("{error:?}").contains(invalid));
            }
        }
    }
    let max_id = u64::MAX.to_string();
    for position in 0..3 {
        let mut ids = ["1", "2", "3"];
        ids[position] = &max_id;
        assert!(prepare_voice_move(&factory, ids[0], ids[1], ids[2]).is_ok());
    }
}
