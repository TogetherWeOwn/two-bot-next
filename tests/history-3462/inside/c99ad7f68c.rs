//! Fix 99ad7f68c (#2211): a refused `/myroom` looks like every other refused room command.
//! The old reply was plain text instead of the styled card.

use super::*;

async fn refusal(name: &str) -> InteractionResponse {
    let access = open_access();
    access
        .lock()
        .unwrap()
        .command_roles
        .insert(name.to_owned(), vec![7]);
    let runtime = limit_room_runtime(Trace::default(), access, Vec::new()).await;
    let request = voice_interaction_as(Some(command_data(name, Vec::new())), None, MEMBER);
    let (_, reply) = handle_capture(&runtime, &request).await;
    reply.expect("a refusal")
}

#[tokio::test]
async fn every_refused_room_command_looks_the_same() {
    let limit = refusal("limit").await;
    assert!(limit
        .data
        .as_ref()
        .is_some_and(|data| data.embeds.is_some()));
    for name in ["unlimit", "reclaim", "myroom"] {
        assert_eq!(refusal(name).await, limit, "/{name}");
    }
}
