#!/usr/bin/env bash
# The real-engine check of `aero1553 sql --profile iceberg` (L1-OUT-006, L2-CLI-026,
# L2-WRT-031): Trino, in a container, creates the table the decoder's statement describes,
# registers files `decode --parquet-profile iceberg` wrote with Iceberg's add_files, and reads
# them back. The row count and two column sums must be the CSV's. One table of each
# --time-stamp kind. Needs docker, python3 and a built aero1553.
#
#   scripts/trino-check.sh [path/to/aero1553]
#
# TRINO_IMAGE overrides the image (default pinned below). The Impala statement has no free
# engine to run in; the conformance oracles and python/tests/test_sql.py cover it.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=$(realpath "${1:-$ROOT/rust/target/release/aero1553}")
IMAGE=${TRINO_IMAGE:-trinodb/trino:476}
WORK=$(mktemp -d)
NAME=aero1553-trino-$$
cleanup() {
    # Trino's files belong to the container's user: remove them from inside it.
    docker exec "$NAME" rm -rf /lake/metastore /lake/warehouse >/dev/null 2>&1 || true
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    rm -rf "$WORK" 2>/dev/null || true
}
trap cleanup EXIT

mkdir -p "$WORK/catalog" "$WORK/lake/files/ts" "$WORK/lake/files/count" "$WORK/golden"
python3 "$ROOT/tests/golden/golden.py" --out "$WORK/golden" a-small freerun-small >/dev/null
A="$WORK/golden/golden.draw.data.1553.aa.unused.mie_irig"
F="$WORK/golden/golden.draw.data.1553.fr.unused.mie_irig"

"$BIN" decode "$A" --format parquet --parquet-profile iceberg --year 2024 \
    -o "$WORK/lake/files/ts/a.parquet" 2>/dev/null
"$BIN" decode "$A" -o "$WORK/ts.csv" 2>/dev/null
"$BIN" decode "$F" --format parquet --parquet-profile iceberg \
    -o "$WORK/lake/files/count/fr.parquet" 2>/dev/null
"$BIN" decode "$F" -o "$WORK/count.csv" 2>/dev/null
"$BIN" sql --profile iceberg --time-stamp timestamp --table ts \
    --location local:///lake/warehouse/mil1553/ts -o "$WORK/lake/ts.sql"
"$BIN" sql --profile iceberg --time-stamp count --table count \
    --location local:///lake/warehouse/mil1553/count -o "$WORK/lake/count.sql"

cat > "$WORK/catalog/iceberg.properties" <<'EOF'
connector.name=iceberg
iceberg.catalog.type=TESTING_FILE_METASTORE
hive.metastore.catalog.dir=local:///lake/metastore
fs.native-local.enabled=true
local.location=/
iceberg.add-files-procedure.enabled=true
EOF
# The container's user is not the runner's.
chmod -R a+rwX "$WORK/lake" "$WORK/catalog"

docker run -d --name "$NAME" -v "$WORK/catalog:/etc/trino/catalog:ro" \
    -v "$WORK/lake:/lake" "$IMAGE" >/dev/null
trino() { docker exec "$NAME" trino --output-format TSV "$@"; }
for _ in $(seq 1 90); do
    if trino --execute "SELECT 1" >/dev/null 2>&1; then break; fi
    sleep 2
done
trino --execute "SELECT 1" >/dev/null

trino --execute "CREATE SCHEMA iceberg.mil1553 WITH (location = 'local:///lake/warehouse/mil1553')"
status=0
for table in ts count; do
    trino --file "/lake/$table.sql"
    trino --execute "ALTER TABLE iceberg.mil1553.\"$table\" EXECUTE add_files(location => 'local:///lake/files/$table', format => 'PARQUET')"
    got=$(trino --execute "SELECT count(*), count(rt), coalesce(sum(wd01), 0), coalesce(sum(error_code), 0) FROM iceberg.mil1553.\"$table\"")
    want=$(python3 - "$WORK/$table.csv" <<'EOF'
import csv, sys
with open(sys.argv[1], newline="") as fh:
    rows = list(csv.DictReader(fh))
word = lambda r, k: int(r[k], 16) if r[k] else 0
print(len(rows), sum(1 for r in rows if r["RT"]), sum(word(r, "WD01") for r in rows),
      sum(word(r, "ERROR_CODE") for r in rows), sep="\t")
EOF
)
    echo "$table: trino=[$got] csv=[$want]"
    [ "$got" = "$want" ] || status=1
done
kind=$(trino --execute "SELECT data_type FROM iceberg.information_schema.columns WHERE table_schema = 'mil1553' AND table_name = 'ts' AND column_name = 'time_stamp'")
echo "ts.time_stamp: $kind"
[ "$kind" = "timestamp(6) with time zone" ] || status=1
exit $status
