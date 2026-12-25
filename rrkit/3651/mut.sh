. rrkit/env.sh; mkdir -p ~/w3651/ev ~/kit; cp $KIT/3651/* ~/kit/; pg; co ~/w3651/mut 3651; cd ~/w3651/mut
python3 - <<'P'
p='crates/discord/src/repost.rs'; s=open(p).read(); o='self.retry_admission_blocked(|_| self.delete_message(channel_id, message_id, reason))\n            .await'; assert s.count(o)==1; open(p,'w').write(s.replace(o,'self.delete_message(channel_id, message_id, reason).await'))
p='crates/bot/src/scheduled_sticky.rs'; s=open(p).read(); o='if self.tick_started.elapsed() > LAST_CLAIM {'; assert s.count(o)==1; open(p,'w').write(s.replace(o,'if self.tick_started.elapsed() > LAST_CLAIM * 100 {'))
P
git diff --stat
printf '\n#[cfg(test)]\n#[path = "review_probe.rs"]\nmod review_probe;\n' >> crates/bot/src/scheduled_jobs.rs; cat ~/kit/review_probe.rs ~/kit/review_probe_head2.rs > crates/bot/src/review_probe.rs
find crates -type f | xargs touch; bash ~/kit/build.sh mut; bash ~/kit/run.sh mut mut probes-mut 5 review_probe & bash ~/kit/run.sh mut mut pr20-mut 5 scheduled_jobs::sticky_tests & wait
