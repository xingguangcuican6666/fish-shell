# The mkdir builtin only exists where fish has no external mkdir (Windows). These checks use
# `builtin mkdir` directly, so they exercise the builtin even though littlecheck substitutes the
# non-Windows build here; that build has no such builtin, hence the skip.
# RUN: %fish %s
# REQUIRES: %fish -c "builtin -q mkdir"

# CLEANUP: rm -rf $tmpdir

set -g tmpdir (mktemp -d)
command rm -rf $tmpdir

builtin mkdir $tmpdir
echo $status
# CHECK: 0

builtin mkdir -p $tmpdir/a/b/c
echo $status
# CHECK: 0
test -d $tmpdir/a/b/c; and echo nested-ok
# CHECK: nested-ok

# -p is idempotent, but plain mkdir on an existing directory fails.
builtin mkdir -p $tmpdir/a/b/c
echo $status
# CHECK: 0
builtin mkdir $tmpdir/a/b/c 2>/dev/null
echo $status
# CHECK: 1

# -m is accepted but has no effect on Windows, where directories have no permission bits.
builtin mkdir -m 0700 $tmpdir/mode
echo $status
# CHECK: 0

# -v prints one line per directory created, parents first.
builtin mkdir -pv $tmpdir/v/p/q | string replace -r ".*/([^/]+)'" '$1'
# CHECK: v
# CHECK: p
# CHECK: q

# Missing operands and malformed modes are usage errors.
builtin mkdir 2>/dev/null
echo $status
# CHECK: 2
builtin mkdir -m 999 $tmpdir/bad-mode 2>/dev/null
echo $status
# CHECK: 2

# GNU scripts probe `--version`; the builtin answers it.
builtin mkdir --version >/dev/null
echo $status
# CHECK: 0

command rm -rf $tmpdir
