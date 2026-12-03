# Phase 4c: every join recorded and measured, >=98% delivered, zero 4017 and zero media.
def count: type == "number" and . >= 0 and . == floor;
{ joins: $joins,
  attempts: length,
  delivered: map(select(.status == "200" and .self_deaf == true and (.opus_frames_sent | type == "number" and . > 0))) | length,
  unmeasured: map(select((.close_4017 | count | not) or (.media_datagrams | count | not) or .stop_confirmed != true)) | length,
  close_4017: map(.close_4017 | numbers) | add,
  media_datagrams: map(.media_datagrams | numbers) | add }
| ., (.attempts == .joins and .delivered * 50 >= .joins * 49 and .unmeasured == 0 and .close_4017 == 0 and .media_datagrams == 0)
