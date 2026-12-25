T="bash $HOME/k3659/kit/t.sh"; G=gateway_tests::command_backlog; N="--nocapture --test-threads=1"
$T base-new-tests base d a_repeat_of_a_started a_refused_lookup messages_behind another_member & $T neg-bound neg d rv_waiting --nocapture & wait
for p in rv_six rv_a_refusal verify_two; do $T base-$p base d $p --nocapture & done; wait
for i in 1 2 3; do $T neg-stalled-$i neg g stalled_member --test-threads=1 text_command_burst; done
$T base-fullcrash base g $G::a_repeat_of $N & $T base-roomcrash base g $G::a_crash_with $N & wait
$T base-prefix base g $G::verify_prefix $N
