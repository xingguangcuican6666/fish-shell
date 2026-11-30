# Completions for the Windows `dir` builtin, which lists directories like `ls`.
# Only the switches the builtin actually implements are offered.

complete -c dir -s a -l all -d "Show hidden"
complete -c dir -s A -l almost-all -d "Show hidden"
complete -c dir -s 1 -d "List one entry per line"
complete -c dir -s d -l directory -d "List directories, not their content"
complete -c dir -s F -l classify -d "Append filetype indicator (*/=>@|)"
complete -c dir -s h -l human-readable -d "Human readable sizes"
complete -c dir -s l -l long -d "Long listing format"
complete -c dir -s p -d "Append filetype indicator"
complete -c dir -s r -l reverse -d "Reverse sort order"
complete -c dir -s S -d "Sort by size"
complete -c dir -s t -d "Sort by modified time, most recent first"
complete -c dir -l help -d "Display help and exit"
complete -c dir -l version -d "Display version and exit"
