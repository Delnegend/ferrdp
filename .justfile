@default:
    just --list

check:
    cargo fmt --all --check
    cargo clippy --workspace --locked --all-targets -- -D warnings
    cargo test --workspace --locked
    cargo test --release -p pixel-simd --locked
    cargo build --workspace --locked

version action ver="":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{action}}" in
      get)
        python3 -c "import tomllib; print(tomllib.load(open('Cargo.toml', 'rb'))['workspace']['package']['version'])"
        ;;
      set)
        [ -n "{{ver}}" ] || { echo "usage: just version set X.Y.Z" >&2; exit 1; }
        sed -i -E '0,/^version = ".*"/s//version = "{{ver}}"/' Cargo.toml
        cargo update -w --quiet
        ;;
      *) echo "usage: just version get|set X.Y.Z" >&2; exit 1 ;;
    esac

ironrdp action dir="../IronRDP" target="upstream/master":
    #!/usr/bin/env bash
    set -euo pipefail
    repo="https://github.com/Delnegend/IronRDP"
    rewrite_patches() {
      python3 - "$@" <<'PY'
    import re, sys
    from pathlib import Path

    mode, arg1 = sys.argv[1], sys.argv[2]
    arg2 = sys.argv[3] if len(sys.argv) > 3 else ""
    p = Path("Cargo.toml")
    lines = p.read_text().splitlines(keepends=True)
    in_patch = False
    out = []
    for line in lines:
        stripped = line.strip()
        if stripped.startswith("["):
            in_patch = stripped == "[patch.crates-io]"
        elif in_patch:
            m = re.match(r"^(ironrdp-[a-z0-9-]+)\s*=\s*\{.*\}\s*$", stripped)
            if m:
                crate = m.group(1)
                if mode == "local":
                    line = crate + ' = { path = "' + arg1.rstrip("/") + '/crates/' + crate + '" }\n'
                else:
                    line = crate + ' = { git = "' + arg1 + '", rev = "' + arg2 + '" }\n'
        out.append(line)
    p.write_text("".join(out))
    PY
    }
    case "{{action}}" in
      local)
        [ -d "{{dir}}/crates/ironrdp-server" ] || {
          echo "missing {{dir}}; clone first: git clone -b ferrdp $repo {{dir}}" >&2
          exit 1
        }
        rewrite_patches local "{{dir}}"
        cargo fetch --offline
        echo "Switched [patch.crates-io] to local {{dir}}"
        ;;
      pin)
        [ -d "{{dir}}/.git" ] || { echo "missing git repo at {{dir}}" >&2; exit 1; }
        if [ -n "$(git -C "{{dir}}" status --porcelain)" ]; then
          echo "{{dir}} has uncommitted changes; commit and push first." >&2
          exit 1
        fi
        rev="$(git -C "{{dir}}" rev-parse HEAD)"
        if ! git -C "{{dir}}" branch -r --contains "$rev" | grep -q 'origin/'; then
          echo "commit $rev in {{dir}} is not pushed to origin; push first." >&2
          exit 1
        fi
        rewrite_patches pin "$repo" "$rev"
        cargo fetch
        echo "Pinned [patch.crates-io] to $repo @ $rev"
        ;;
      sync)
        [ -d "{{dir}}/.git" ] || { echo "missing git repo at {{dir}}" >&2; exit 1; }
        git -C "{{dir}}" remote get-url upstream >/dev/null 2>&1 || \
          git -C "{{dir}}" remote add upstream https://github.com/Devolutions/IronRDP.git
        git -C "{{dir}}" fetch upstream --tags
        git -C "{{dir}}" checkout ferrdp
        git -C "{{dir}}" rebase "{{target}}"
        echo "Rebased ferrdp onto {{target}}. Test with 'just ironrdp local', then push and run 'just ironrdp pin'."
        ;;
      *)
        echo "usage: just ironrdp local|pin|sync [dir=../IronRDP] [target=upstream/master]" >&2
        exit 1
        ;;
    esac
