# env.sh: gives a GitHub runner what the kits expect, and `co DIR PR|main` which checks out one tested commit and checks its tree
export GIT_TERMINAL_PROMPT=0 KIT=$PWD/rrkit; RP=$(dirname "$(readlink -f "$(command -v rustup || command -v cargo)")")
S(){ awk -v p=$1 -v c=$2 '$1==p{print $c}' $KIT/stack.txt; }
[ -d /usr/local/cargo/bin ] || { sudo mkdir -p /usr/local/cargo; sudo ln -sfn "$RP" /usr/local/cargo/bin; }; export PATH=/usr/local/cargo/bin:$PATH
[ -n "${RUSTUP_HOME:-}" ] && { sudo ln -sfn "$RUSTUP_HOME" /usr/local/rustup; [ -e ~/.rustup ] || ln -s "$RUSTUP_HOME" ~/.rustup; }
co(){ local c; [ $2 = main ] && c=$(S 3649 4) || c=$(S $2 2); [ -d ~/src.git ] || { git init -q --bare ~/src.git; git -C ~/src.git fetch -q https://github.com/TogetherWeOwn/two-bot-next.git review/release-stack-two-bot; }
  rm -rf $1; git clone -q --no-checkout ~/src.git $1 2>/dev/null; git -C $1 fetch -q ~/src.git $c; git -C $1 -c advice.detachedHead=false checkout -q --detach $c; local t; t=$(git -C $1 rev-parse 'HEAD^{tree}'); [ $2 = main ] || [ $t = $(S $2 3) ] || { echo TREE MISMATCH; exit 9; }; (cd $1 && rustup toolchain install >/dev/null 2>&1); echo "$2 commit $c tree $t"; }
pg(){ grep -q agent-testdb /etc/hosts || echo '127.0.0.1 agent-testdb' | sudo tee -a /etc/hosts >/dev/null
  sudo docker rm -f agent-testdb >/dev/null 2>&1;  sudo docker run -d -q --name agent-testdb -p 127.0.0.1:5432:5432 -e POSTGRES_USER=agent_test -e POSTGRES_HOST_AUTH_METHOD=trust postgres:18 -c max_connections=300 -c jit=off >/dev/null
  for i in $(seq 40); do sudo docker exec agent-testdb pg_isready -q -h 127.0.0.1 -U agent_test && break; sleep 1; done; sudo docker exec agent-testdb createdb -h 127.0.0.1 -U agent_test two_bot_test_review; sudo docker exec agent-testdb postgres --version; }
