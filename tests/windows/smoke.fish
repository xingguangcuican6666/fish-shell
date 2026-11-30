# System-level smoke test for the Windows port.
#
# Runs outside the regular littlecheck suite (which assumes a POSIX environment with
# /bin/sh, mktemp, grep and friends) and only exercises what the port is expected to get
# right by itself: the virtual drive-rooted paths, redirection, pipes and sourcing.
#
# Usage:  fish tests/windows/smoke.fish
#         wine C:/path/to/fish.exe Z:/path/to/tests/windows/smoke.fish
# Exits 0 when every check passes, 1 otherwise.
#
# Every check is a small self-contained script passed to a child fish, so the parent's
# variables and cwd cannot leak between checks. The checks use builtins only: the Windows
# coreutils (mkdir, touch, rm) may not exist on the machine running this.

set -g failures 0
set -g fish_exe (status fish-path)

# Every check runs in a child fish whose working directory is the repository, so scratch files
# must go to %TEMP% (never $PWD); this also keeps the checkout clean.
set -g scratch (path normalize $TEMP)
or set -g scratch (path normalize $TMP)

# run_in_child SCRIPT — run SCRIPT with a fresh fish. The child gets the path of the fish
# binary under test in $__fish_exe, so nested shells do not depend on PATH.
function run_in_child
    set -l prelude "set -g __fish_exe " (string escape -- $fish_exe) \
        "; set -g __scratch " (string escape -- $scratch) "; "
    $fish_exe -c "$prelude$argv[1]" | string collect
end

# check NAME EXPECTED SCRIPT
function check
    set -l name $argv[1]
    set -l expected $argv[2]
    set -l actual (run_in_child $argv[3])
    if test "$actual" = "$expected"
        echo "ok   $name"
    else
        echo "FAIL $name"
        echo "     expected: [$expected]"
        echo "     actual:   [$actual]"
        set -g failures (math $failures + 1)
    end
end

# The inherited working directory must be virtual (`/z/...`), not `Z:\...`.
check 'pwd is virtual' 1 '
    string match -qr "^/" -- $PWD; and echo 1; or echo 0'

# cd out of the startup directory and back must stay virtual.
check 'relative cd stays virtual' 1 '
    cd ..; string match -qr "^/" -- $PWD; and echo 1; or echo 0'

# Pipelines into builtins (regression: a widowed pipe used to report EWOULDBLOCK).
check 'pipe into read' 'alpha beta' '
    echo alpha beta | read -a parts; echo $parts'
check 'pipe into source' 'piped-ok' '
    echo "echo piped-ok" | source'

# Windows has no mkdir executable; fish's startup scripts need `mkdir -p` to create the cache
# directory, so the builtin must cover it.
check 'mkdir -p from builtin' 'created 0' '
    set d $__scratch/smoke-mkdir-(random)
    mkdir -p $d/a/b
    echo created $status'
check 'mkdir is available' '1' '
    type -q mkdir; and echo 1; or echo 0'

# uname comes from the builtin on Windows; `__fish_uname` is what the prompt scripts call.
check 'uname reports Windows_NT' 'Windows_NT' '
    uname -s'
check '__fish_uname is Windows_NT' 'Windows_NT' '
    __fish_uname'
check 'uname -r is an NT version' '1' '
    string match -qr "^[0-9]+[.][0-9]+[.][0-9]+\$" -- (uname -r); and echo 1; or echo 0'
check 'uname -m is a machine type' '1' '
    contains -- (uname -m) x86_64 aarch64 i686 arm64; and echo 1; or echo 0'

# Windows ships no ls executable; fish's ls.fish function wraps `command ls`, so the builtin
# has to answer both spellings (`dir` shares the implementation).
check 'ls is available' '1' '
    type -q ls; and echo 1; or echo 0'
check 'dir is a builtin' '1' '
    type -q dir; and echo 1; or echo 0'
check 'ls lists a directory' '2' '
    set d $__scratch/smoke-ls-(random)
    mkdir -p $d
    echo x > $d/a
    echo y > $d/b
    builtin ls $d | count
    command -q rm; and rm -rf $d
    true'
check 'ls -a lists dot files' '0 1' '
    set d $__scratch/smoke-lsa-(random)
    mkdir -p $d
    echo x > $d/.hidden
    echo y > $d/visible
    echo (builtin ls $d | string match -q .hidden; and echo 1; or echo 0) (builtin ls -a $d | string match -q .hidden; and echo 1; or echo 0)
    command -q rm; and rm -rf $d
    true'
check 'ls reports a missing path' '1' '
    builtin ls $__scratch/does-not-exist-(random) 2>/dev/null; echo $status'
check 'ls -F marks directories' '1' '
    set d $__scratch/smoke-lsf-(random)
    mkdir -p $d/sub
    builtin ls -F $d | string match -qr "^sub/\$"; and echo 1; or echo 0
    command -q rm; and rm -rf $d
    true'

# Redirection, reading back through fish paths.
check 'redirection round trip' 'first second' '
    set d $__scratch/smoke-(random)
    echo first > $d.txt
    echo second >> $d.txt
    read -z -l < $d.txt | string join " "
    command -q rm; and rm -f $d.txt
    true'

# Globbing over a virtual path with a drive-rooted component.
check 'glob through drive root' 1 '
    set d $__scratch/smoke-glob-(random)
    echo x > $d.txt
    set -l matched 0
    string match -qr "smoke-glob-" -- $d*; and set matched 1
    command -q rm; and rm -f $d.txt
    echo $matched'

# Sourcing a file by its virtual path.
check 'source through drive root' 'from-script' '
    set d $__scratch/smoke-src-(random)
    echo "echo from-script" > $d.fish
    source $d.fish
    command -q rm; and rm -f $d.fish
    true'

# Status codes and logical operators.
check 'true/false status' '0 1' '
    true; echo -n $status" "; false; echo $status'
check 'and/or/not' 'yes no yes' '
    true; and echo -n yes; echo -n " "
    false; or echo -n no; echo -n " "
    not false; and echo yes'
check 'command substitution' 'abc' '
    echo (string join "" a b c)'
check 'command substitution x2' 'a b' '
    echo (printf "a") (printf "b")'

# On Windows, exit codes are 32-bit and must not be clamped to 255 (Windows keeps the
# low byte in $? but fish reports the full value). Fish variables are case-sensitive even
# though Windows environment lookups are not, so this must be `SystemRoot`.
if set -q SystemRoot
    check 'exit code above 255' '300' '
        $__fish_exe -c "exit 300"; echo $status'
    check 'large exit code from a function' '300' '
        function g; return 300; end; g; echo $status'
    # A 32-bit exit code above i32::MAX (a program returning -1) used to trip the sanity assert
    # in ProcStatus::from_exit_code and crash the shell. `$status` keeps the signed spelling the
    # Windows shell itself reports.
    check 'negative exit code is not a crash' '-1' '
        $__fish_exe -c "cmd /c exit -1"; echo $status'
end

# External programs: the smoke test must run somewhere that has at least one of these.
if command -q findstr
    check 'pipe into external program' 'abc' '
        echo abc | findstr b'
else if command -q cat
    check 'pipe into external program' 'abc' '
        echo abc | cat'
end

# A script fed through stdin: the inherited pipe handle may not support peeking, so the
# reader has to fall back to a plain read (regression: the child saw EOF immediately).
check 'script from stdin pipe' 'from-stdin' '
    echo "echo from-stdin" | $__fish_exe --no-config'

# `command` must still run a builtin that has no executable on PATH, as POSIX shells do.
check 'command runs a builtin' 'hi0' '
    command echo -n hi; echo $status'

# Redirecting to a directory is an error (EISDIR), not a silently successful open.
check 'redirect onto a directory' '1' '
    begin; end >. ; echo $status'

# Universal variables must survive across processes (file locking + atomic rename).
check 'uvar round trip' 'value' '
    set -gx XDG_CONFIG_HOME $__scratch/smoke-cfg-(random)
    $__fish_exe -c "set -U smoke_test value"
    $__fish_exe -c "echo \$smoke_test"
    command -q rm; and rm -rf $XDG_CONFIG_HOME
    true'

if test $failures -ne 0
    echo "$failures check(s) failed"
    exit 1
end
echo 'all checks passed'
