#!/bin/bash
# matrix.sh OUT [HOSTS] [SCENES] [NETS] [SECS]: compares hosts, three streams at a time.
OUT=$1; H=${2:-pane sunshine} SC=${3:-type scroll pages} N=${4:-lan 5g lte weak} T=${5:-15}
declare -A K=([lan]=20000 [5g]=15000 [lte]=8000 [weak]=3000)
cd "$(dirname "$(realpath "$0")")"; mkdir -p "$OUT"
for n in $N; do for s in $SC; do for h in $H; do
    rm -rf "$OUT/$h-$s-$n"; echo "$OUT/$h-$s-$n $h $s $n $T ${K[$n]}"
done; done; done | xargs -P${JOBS:-3} -L1 ./run.sh | sort -k4,4 -k3,3 -k2,2 | tee "$OUT/results"
