#!/usr/bin/env fish
# Move the tags PornVault wrote into MP4/M4V/MOV files (`----:com.pornvault:*`:
# cover, preview, source) to Lewdex's namespace (`----:com.lewdex:*`), #187.
#
# Usage: scripts/migrate-tags-to-lewdex.fish [-n | --dry-run] [PATH...]
#   PATH: files or folders, searched recursively; default $MEDIA_ROOT, else ./media.
#   --dry-run: list what would change, write nothing.
#
# Needs python-mutagen (Arch: pacman -S python-mutagen). Mutagen rewrites
# the moov box and fixes the chunk offsets; the media data is untouched, so
# content IDs (ratings, the log) stay. A file that already has a
# com.lewdex value for a name keeps it and only loses the old one.
# Stop the server first, and keep a backup: this writes the files in place.

argparse h/help n/dry-run -- $argv; or exit 2
if set -q _flag_help
    sed -n '2,13p' (status filename) | string replace -r '^# ?' ''
    exit 0
end

if not python3 -c 'import mutagen.mp4' 2>/dev/null
    echo "python-mutagen is missing (Arch: pacman -S python-mutagen)" >&2
    exit 1
end

set -l roots $argv
if test (count $roots) -eq 0
    set roots (set -q MEDIA_ROOT; and echo $MEDIA_ROOT; or echo ./media)
end

set -l dry 0
set -q _flag_dry_run; and set dry 1

# One Python process for all files, which come NUL-separated on stdin (no
# argument-length limit). It prints a line per changed or failed file and
# exits 1 if any file failed.
find $roots -type f \( -iname '*.mp4' -o -iname '*.m4v' -o -iname '*.mov' \) -print0 | python3 -c '
import os, sys
from mutagen.mp4 import MP4

OLD, NEW = "----:com.pornvault:", "----:com.lewdex:"
dry = sys.argv[1] == "1"
paths = [os.fsdecode(p) for p in sys.stdin.buffer.read().split(b"\0") if p]
changed = failed = 0
for path in paths:
    try:
        f = MP4(path)
        if f.tags is None:
            continue
        old = [k for k in f.tags.keys() if k.startswith(OLD)]
        if not old:
            continue
        for k in old:
            new = NEW + k[len(OLD):]
            if new not in f.tags:
                f.tags[new] = f.tags[k]
            del f.tags[k]
        names = ", ".join(k[len(OLD):] for k in old)
        if not dry:
            f.save()
        print(("would move " if dry else "moved ") + names + ": " + path)
        changed += 1
    except Exception as e:
        print("FAILED " + path + ": " + str(e), file=sys.stderr)
        failed += 1
print(("would change " if dry else "changed ") + str(changed) + " of " + str(len(paths)) + " MP4/M4V/MOV files" + (", " + str(failed) + " failed" if failed else ""))
sys.exit(1 if failed else 0)
' $dry
