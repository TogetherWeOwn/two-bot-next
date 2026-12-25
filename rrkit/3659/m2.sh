T="bash $HOME/k3659/kit/t.sh"; G=gateway_tests::command_backlog; N="--nocapture --test-threads=1"
$T merged-d-suite merged d --skip verify_ --skip rv_
for p in rv_six rv_waiting rv_a_refusal; do $T merged-$p merged d $p --nocapture & done; wait
$T merged-two merged d verify_two --nocapture
for i in 1 2 3; do $T merged-stalled-$i merged g stalled_member --test-threads=1 text_command_burst; done
for i in 1 2; do $T merged-fullcrash-$i merged g $G::a_repeat_of $N & $T merged-roomcrash-$i merged g $G::a_crash_with $N & wait; done
$T merged-fullstuck merged g $G::a_stuck_writer_leaves $N & $T merged-roomstuck merged g $G::a_stuck_writer_with $N & wait
for s in commands_waiting an_overlapping a_burst_past a_crash_at; do $T merged-$s merged g $G::$s $N & done; wait
$T merged-order merged g $G::verify_order $N; $T merged-prefix merged g $G::verify_prefix $N
$T merged-commands16 merged g command_runtime_tests text_command --test-threads=16
