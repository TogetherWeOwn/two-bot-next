T="bash $HOME/k3659/kit/t.sh"; G=gateway_tests::command_backlog; N="--nocapture --test-threads=1"
for l in neg-stalled-1 neg-stalled-2 neg-stalled-3 base-roomcrash; do f=~/w3659/out/$l.log; echo "## $l | $(grep -aoE '^test result.{0,70}' $f | tail -1) | $(tail -1 $f)"; grep -aoE '(VERIFY|REPORT) .*' $f | cut -c1-330; grep -aE '^test .*FAILED$|left:|right:|dropped messages' $f | cut -c1-200; done
$T base-fullcrash base g $G::a_repeat_of $N & $T base-prefix base g $G::verify_prefix $N & wait
$T base-over base g $G::more_stalled $N
$T base-stalled base g text_command_burst --test-threads=1
