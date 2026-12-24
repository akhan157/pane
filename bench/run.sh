#!/bin/bash
# run.sh OUT HOST SCENE NET SECS [KBPS]
#   HOST pane|sunshine   SCENE type|scroll|pages   NET lan|5g|lte|weak
# Streams a hidden desktop across a simulated link. Needs no root and never touches the real
# desktop, its input devices, or the installed services.
set -u
HERE=$(dirname "$(realpath "$0")"); ROOT=$(dirname "$HERE")
export OUT=$(realpath -m "$1") HOST=$2 SCENE=$3 NET=$4 SECS=$5 KBPS=${6:-10000}
export HERE ROOT BIN=${BIN:-$ROOT/target/release}
case ${STAGE:-0} in
0)  mkdir -p "$OUT"; export STAGE=1
    export REAL_UID=$(id -u) REAL_GID=$(id -g)
    timeout -k 2 $((SECS + 40)) unshare -Urn --mount --pid --fork --kill-child --mount-proc "$0" "$@" </dev/null >"$OUT/log" 2>&1
    grep -h ^RESULT "$OUT/client" || { echo "no result, see $OUT"; exit 1; } ;;
1)  # host -- router -- client, so that packets are split before they reach the simulated link.
    ip link set lo up
    unshare -n sleep 1000 & R=$!; unshare -n sleep 1000 & C=$!; sleep .2
    case $NET in                                     # the same for `pane-bench link`
        lan)  export LINK="1500 300 0 5000" ;;
        5g)   export LINK="20000 40 0 650" ;;
        lte)  export LINK="30000 12 0.5 200" ;;
        weak) export LINK="45000 5 1 85" ;;
    esac
    r() { nsenter -t $R -n "$@"; }; c() { nsenter -t $C -n "$@"; }
    ip link add h0 type veth peer name h1 netns $R && unset LINK
    r ip link add c1 type veth peer name c0 netns $C
    ip addr add 10.9.1.1/24 dev h0; r ip addr add 10.9.1.2/24 dev h1
    r ip addr add 10.9.2.2/24 dev c1; c ip addr add 10.9.2.1/24 dev c0
    ip link set h0 up; r ip link set h1 up; r ip link set c1 up; c ip link set c0 up; c ip link set lo up
    r sysctl -qw net.ipv4.ip_forward=1
    ip route add default via 10.9.1.2; c ip route add default via 10.9.2.2
    ethtool -K h0 gso off tso off gro off tx-udp-segmentation off >/dev/null 2>&1
    c ethtool -K c0 gso off tso off gro off tx-udp-segmentation off >/dev/null 2>&1
    case $NET in                                     # one way delay, rate, loss, 200 ms of queue
        lan)  Q="delay 1500us rate 300mbit limit 5000" ;;
        5g)   Q="delay 20ms rate 40mbit limit 650" ;;
        lte)  Q="delay 30ms rate 12mbit loss 0.5% limit 200" ;;
        weak) Q="delay 45ms rate 5mbit loss 1% limit 85" ;;
    esac
    r tc qdisc add dev c1 root netem $Q
    r tc qdisc add dev h1 root netem ${Q%% rate*} rate 20mbit limit 1000
    c ping -c2 -i.2 10.9.1.1 | tail -1
    export STAGE=2 CNS=$C XDG_CONFIG_HOME=$OUT/config XDG_DATA_HOME=$OUT/data XDG_STATE_HOME=$OUT/state
    export KWIN_WAYLAND_NO_PERMISSION_CHECKS=1
    unset WAYLAND_DISPLAY DISPLAY
    mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME"
    dbus-run-session kwin_wayland --virtual --no-lockscreen --width 1920 --height 1080 \
        --socket pane-bench-$REAL_UID-$RANDOM --exit-with-session "$0 $*" 2>&1 ;;
2)  PB=$HERE/target/release/pane-bench
    c() { nsenter -t $CNS -n "$@"; }
    export XDG_CURRENT_DESKTOP=KDE XDG_SESSION_TYPE=wayland
    [ $SCENE = check ] || $PB app $SCENE 2>"$OUT/app" &
    if [ $HOST = pane ]; then

        RUST_LOG=${RUST_LOG:-info,paned=debug} "$BIN/paned" serve 0.0.0.0:48990 --no-mdns --config-dir "$OUT/config" --im-socket "$OUT/im" >"$OUT/host" 2>&1 &
        sleep 1.5
        URI=$("$BIN/paned" pair --config-dir "$OUT/config" | grep -om1 'pane://[^ ]*')
        if [ $SCENE = check ]; then
            $PB check "$URI" "$OUT" >"$OUT/client" 2>"$OUT/client.err"
        else
            [ -z "${IMAGE:-}" ] || (sleep 3; wl-copy -t image/png <"$IMAGE") &
            [ -z "${LINK:-}" ] || {
                $PB link 127.0.0.1:48989 127.0.0.1:48990 $LINK &
                c() { BENCH_HOST=127.0.0.1 BENCH_PORT=48989 "$@"; }
            }
            BENCH_HOST=10.9.1.1 c $PB pane "$URI" $SCENE $SECS "$HOST $SCENE $NET" >"$OUT/client" 2>"$OUT/client.err"
        fi
    else
        cat >"$OUT/sunshine.conf" <<C
capture = kwin
encoder = vaapi
adapter_name = $(grep -oP '^adapter_name = \K.*' ~/.config/sunshine/sunshine.conf)
vaapi_strict_rc_buffer = enabled
minimum_fps_target = 5
stream_audio = disabled
upnp = disabled
file_state = $OUT/state.json
credentials_file = $OUT/creds.json
log_path = $OUT/sunshine.log
file_apps = $OUT/apps.json
C
        echo '{"env":{},"apps":[{"name":"Desktop"}]}' >"$OUT/apps.json"
        mkfifo "$OUT/pin"; sleep 1000 >"$OUT/pin" &
        sunshine -0 "$OUT/sunshine.conf" <"$OUT/pin" >"$OUT/host" 2>&1 &
        for _ in $(seq 60); do c curl -s -m1 http://10.9.1.1:47989/serverinfo >/dev/null && break; sleep .2; done
        (sleep 1; echo 1234 >"$OUT/pin") &
        c $HERE/target/moonlight pair 10.9.1.1 "$OUT/keys" 1234 2>"$OUT/client.err"
        c $HERE/target/moonlight run 10.9.1.1 "$OUT/keys" $KBPS 2>>"$OUT/client.err" |
            $PB stream ${CODEC:-hevc} $SCENE $SECS "$HOST-$KBPS $SCENE $NET" >"$OUT/client" 2>>"$OUT/client.err"
    fi
    kill $(jobs -p) 2>/dev/null; sleep .3 ;;
esac
