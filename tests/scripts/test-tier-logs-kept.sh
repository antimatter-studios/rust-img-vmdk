#!/usr/bin/env bash
# Every job that runs a tier keeps its logs through rust-fs-core's waiting
# upload action, and no workflow calls a direct actions/upload-artifact.
#
# A tier writes its whole run to tmp/logs/<tier>.log; on a CI runner that log
# disappears with the runner unless a step uploads it. The upload must run on
# `if: always()` so the log survives the failure it explains, and it must go
# through `antimatter-studios/rust-fs-core/.github/actions/upload-artifact@`,
# which waits boundedly for the artifact service before uploading once. A
# direct `actions/upload-artifact` does not wait and fails a job whose tests
# passed.
#
# The check refuses a job that runs a tier and keeps no logs, a direct upload,
# an upload that runs only on success, the wrong path, and an upload that is
# allowed to fail; and it accepts the waiting action on `if: always()`.
#
#   bash tests/scripts/test-tier-logs-kept.sh
set -uo pipefail
cd "$(dirname "$0")/../.."
fails=0
ok() { echo "ok: $1"; }
fail() { echo "FAIL: $1"; fails=$((fails + 1)); }

command -v python3 >/dev/null || { echo "FAIL: python3 is required"; exit 1; }
python3 -c 'import yaml' 2>/dev/null || { echo "FAIL: python3's yaml module is required"; exit 1; }

work="$(mktemp -d "${TMPDIR:-/tmp}/tier-logs-kept.XXXXXX")"
trap 'rm -rf "$work"' EXIT

CORE="antimatter-studios/rust-fs-core/.github/actions/upload-artifact@"

# check WORKFLOW... -> prints "tier_jobs N" then one line per violation;
# exits 1 when there is any. A workflow with a direct upload is refused even
# when its tier logs are also kept.
check() {
    python3 - "$@" <<'PY'
import re, sys, yaml

CORE = "antimatter-studios/rust-fs-core/.github/actions/upload-artifact@"
TIER = re.compile(r"(?:^|[\s;&|])\S*scripts/tier\.sh(?:\s|$)")

def truthy(value):
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        return value.replace("${{", "").replace("}}", "").strip().lower() == "true"
    return bool(value)

def runs_a_tier(steps):
    for step in steps:
        for line in str(step.get("run", "")).splitlines():
            line = line.strip()
            if line and not line.startswith("#") and TIER.search(line):
                return True
    return False

tier_jobs = 0
errors = []
for path in sys.argv[1:]:
    with open(path) as handle:
        doc = yaml.safe_load(handle) or {}
    jobs = doc.get("jobs") or {}
    for name, job in jobs.items():
        steps = [s for s in ((job or {}).get("steps") or []) if isinstance(s, dict)]
        for step in steps:
            uses = str(step.get("uses", "")).strip()
            if "upload-artifact" in uses and not uses.startswith(CORE):
                errors.append(f"{path}: job {name}: uploads directly: {uses}")
        if not runs_a_tier(steps):
            continue
        tier_jobs += 1
        kept = False
        for step in steps:
            uses = str(step.get("uses", "")).strip()
            if not uses.startswith(CORE):
                continue
            cond = str(step.get("if", "")).replace("${{", "").replace("}}", "").strip()
            with_ = step.get("with") or {}
            paths = [p.rstrip("/") for p in str(with_.get("path", "")).split()]
            path_ok = any(p == "tmp/logs" or p.endswith("/tmp/logs") for p in paths)
            if (cond == "always()" and path_ok
                    and not truthy(step.get("continue-on-error", False))):
                kept = True
        if not kept:
            errors.append(
                f"{path}: job {name}: runs a tier but keeps no tmp/logs/ upload "
                f"with if: always() through {CORE}"
            )
print(f"tier_jobs {tier_jobs}")
for error in errors:
    print(error)
sys.exit(1 if errors else 0)
PY
}

# --- The real workflows. ----------------------------------------------------
out="$(check .github/workflows/*.yml)"; status=$?
tier_jobs="$(printf '%s\n' "$out" | sed -n 's/^tier_jobs //p')"
if [ "$status" -eq 0 ] && [ "${tier_jobs:-0}" -ge 7 ]; then
    ok "all $tier_jobs tier jobs keep tmp/logs/ through the waiting core action, and no workflow uses a direct upload"
else
    fail "tier jobs keeping logs: ${tier_jobs:-0} (at least 7); violations: $(printf '%s\n' "$out" | sed 1d | tr '\n' ' ')"
fi

# --- The check refuses what it exists to refuse. ----------------------------
write() {
    cat > "$work/$1.yml" <<EOF
on: pull_request
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: bash ../rust-fs-core/scripts/tier.sh "test (debug)" debug 1 1 -- cargo test
$2
EOF
}

write none ''
write direct '      - uses: actions/upload-artifact@v4
        if: always()
        with:
          path: tmp/logs/'
write extra-direct "      - uses: $CORE
        if: always()
        with:
          path: tmp/logs/
      - uses: actions/upload-artifact@v4
        with:
          name: extra
          path: other/"
write on-success "      - uses: $CORE
        with:
          path: tmp/logs/"
write expression "      - uses: $CORE
        if: \${{ success() }}
        with:
          path: tmp/logs/"
write wrong-path "      - uses: $CORE
        if: always()
        with:
          path: fixtures.tar.gz"
write continue-on-error "      - uses: $CORE
        if: always()
        continue-on-error: true
        with:
          path: tmp/logs/"
write good "      - uses: $CORE
        if: \${{ always() }}
        with:
          name: logs-\${{ github.job }}
          path: tmp/logs/"

for shape in none direct extra-direct on-success expression wrong-path continue-on-error; do
    if check "$work/$shape.yml" >/dev/null; then
        fail "a tier job whose upload is '$shape' is refused"
    else
        ok "a tier job whose upload is '$shape' is refused"
    fi
done
if check "$work/good.yml" >/dev/null; then
    ok "a tier job uploading tmp/logs/ with if: always() through the core action is accepted"
else
    fail "a tier job uploading tmp/logs/ with if: always() through the core action is accepted"
fi

cat > "$work/direct-fuzz.yml" <<'EOF'
on: schedule
jobs:
  fuzz:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/upload-artifact@v4
        with:
          path: fuzz/artifacts/
EOF
if check "$work/direct-fuzz.yml" >/dev/null; then
    fail "a direct actions/upload-artifact use outside a tier job is refused"
else
    ok "a direct actions/upload-artifact use outside a tier job is refused"
fi

[ "$fails" -eq 0 ] || { echo "FAIL  $fails upload/log-retention violation(s)"; exit 1; }
echo "PASS  every upload waits through rust-fs-core and every tier job keeps its log"
