#!/usr/bin/env bash
# side: app
# A saved remote space gets its own nvim and the native Files tree.
set -euo pipefail
case ${1:?setup, play, check} in
  setup)
    mkdir -p /home/box/remote/{repo,.config,.local/state} /tmp/hnv-remote-run
    chmod 700 /tmp/hnv-remote-run
    printf 'remote file\n' > /home/box/remote/repo/remote-only.md
    cat > /home/box/remote-via.sh <<'SH'
#!/bin/sh
exec env -u HC_SCOPE -u HC_TERMINAL_ID HOME=/home/box/remote HC_SESSION=hnv-remote XDG_CONFIG_HOME=/home/box/remote/.config XDG_STATE_HOME=/home/box/remote/.local/state XDG_DATA_HOME=/home/box/remote/.local/share XDG_RUNTIME_DIR=/tmp/hnv-remote-run HERDR_NVIM_RUNTIME_DIR=/tmp/hnv-remote-run/nvim HERDR_NVIM_STATE_DIR=/home/box/remote/.local/state/nvim sh -c "$1"
SH
    chmod +x /home/box/remote-via.sh
    app hc machine add --name fixture --via /home/box/remote-via.sh >/dev/null
    for attempt in $(seq 20); do
      app do space.new '{"machine":"fixture","folder":"/home/box/remote/repo","name":"Remote plugin proof"}' > /tmp/remote-space-result.json && break
      sleep 1
    done
    grep -q 'fixture/' /tmp/remote-space-result.json
    app until 'app ls | grep -q "fixture/"' 15
    # Dismiss the one-time welcome during setup, before filming editor input.
    app do herdr-nvim.welcome >/dev/null
    app until 'app dialog' 10
    app key Escape
    app until '! app dialog' 5
    ;;
  play)
    app key e Super_L
    sleep 8
    app key Escape
    sleep 1
    # The app helper uses the same open command as a file-tree selection.
    app open /home/box/remote/repo/remote-only.md > /tmp/remote-open-result.json || true
    terminal=$(python3 -c 'import json; print(json.load(open("/tmp/remote-open-result.json")).get("terminal", ""))' 2>/dev/null || true)
    if [ -n "$terminal" ]; then app do pane.focus --terminal "$terminal" >/dev/null; fi
    sleep 2
    app type 'iREMOTE_EDIT '
    app key Escape
    app type ':w'
    app key Return
    sleep 1
    app type 'iUNSAVED '
    app key Escape
    app swap /home/box/remote/repo/remote-only.md || true
    sleep 3
    app shot "$SCENE_OUT/remote-preview.png" >/dev/null
    app swap || true
    sleep 2
    # nvim-originated tree keys go through the asynchronous desktop bridge.
    app type '\e'
    sleep 1
    app type '\e'
    sleep 1
    app hc exec --on fixture -- sh -c 's=$(find /tmp/hnv-remote-run/nvim/app -name "*.sock" | head -1); nvim --server "$s" --remote-expr "getpid()"' > /tmp/remote-pid-before 2>/dev/null || true
    # Forget/re-add the client connection; the owning core and buffers stay.
    app hc machine rm fixture >/dev/null
    sleep 1
    app hc machine add --name fixture --via /home/box/remote-via.sh >/dev/null
    sleep 2
    space=$(python3 -c 'import json; print(json.load(open("/tmp/remote-space-result.json"))["space"])')
    for attempt in $(seq 10); do
      app do space.select --id "$space" >/dev/null && break
      sleep 1
    done
    app key e Super_L
    sleep 1
    app key e Super_L
    sleep 2
    ;;
  check)
    app ls > "$SCENE_OUT/spaces.json"
    app status > "$SCENE_OUT/status.json"
    app hc ls --json > "$SCENE_OUT/terminals.json"
    python3 - "$SCENE_OUT/terminals.json" <<'PY'
import json,sys
d=json.load(open(sys.argv[1]))
terms=d.get('terminals',[])
if not any(t.get('address','').startswith('fixture/') and t.get('agent') == 'herdr-nvim' and t.get('where') for t in terms):
    print('FAIL Files opened no remote nvim sidebar')
    sys.exit(1)
PY
    app hc exec --on fixture -- sh -c 's=$(find /tmp/hnv-remote-run/nvim/app -name "*.sock" | head -1); test -n "$s"; nvim --server "$s" --remote-expr "getcwd()"' > "$SCENE_OUT/nvim-cwd.txt"
    grep -q '/home/box/remote/repo' "$SCENE_OUT/nvim-cwd.txt" || { echo 'FAIL nvim is not in the remote folder'; exit 1; }
    app hc exec --on fixture -- cat /home/box/remote/repo/remote-only.md > "$SCENE_OUT/saved.md"
    grep -q REMOTE_EDIT "$SCENE_OUT/saved.md" || { echo 'FAIL nvim did not save the edit on the remote host'; exit 1; }
    app hc exec --on fixture -- sh -c 's=$(find /tmp/hnv-remote-run/nvim/app -name "*.sock" | head -1); nvim --server "$s" --remote-expr "getpid()"' > "$SCENE_OUT/pid-after"
    cmp -s /tmp/remote-pid-before "$SCENE_OUT/pid-after" || { echo 'FAIL reopening Files replaced the remote daemon'; exit 1; }
    app hc exec --on fixture -- sh -c 's=$(find /tmp/hnv-remote-run/nvim/app -name "*.sock" | head -1); nvim --server "$s" --remote-expr "getline(1)"' > "$SCENE_OUT/buffer.txt"
    grep -q UNSAVED "$SCENE_OUT/buffer.txt" || { echo 'FAIL Preview or reopening Files lost unsaved edits'; exit 1; }
    echo 'ok: remote edit saved, same daemon and unsaved edits survived Preview, reconnect, and reopening Files'
    ;;
esac
