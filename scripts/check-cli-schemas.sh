#!/usr/bin/env bash
# Check the installed binary and schemas together, using only a synthetic index.
set -euo pipefail
prefix="${1:?expected installation prefix}"
binary="$prefix/bin/tidyfs"
schemas="$prefix/share/tidyfs/schemas"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/empty" "$work/root/subdir"
printf '%s\n' fixture > "$work/root/subdir/example.txt"

for command in adapters top; do
  file="tidyfs-cli-$command-v1.schema.json"
  cmp "schemas/$file" "$schemas/$file"
done

# Do not invoke any external adapter or initialize the database.
PATH="$work/empty" "$binary" --db "$work/index.db" adapters --format json > "$work/adapters.json"
test ! -e "$work/index.db"
check-jsonschema --schemafile "$schemas/tidyfs-cli-adapters-v1.schema.json" "$work/adapters.json"
grep -Fq '"schema": "tidyfs.cli.adapters/v1"' "$work/adapters.json"

"$binary" --db "$work/index.db" scan "$work/root" --jobs 1 >/dev/null
"$binary" --db "$work/index.db" top --format json > "$work/top.json"
check-jsonschema --schemafile "$schemas/tidyfs-cli-top-v1.schema.json" "$work/top.json"
grep -Fq '/root/subdir' "$work/top.json"
echo "Verified installed adapters and top v1 JSON contracts"
