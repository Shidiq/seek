# s: search files with seek. Enter opens, Ctrl-O reveals in Finder, and Ctrl-D cds
# into the selected folder (seek prints it on stdout; its UI draws on stderr).
#
# Install:  seek shell fish > ~/.config/fish/functions/s.fish
function s --description 'Search files with seek; Ctrl-D cds into the selected folder'
    set -l dir (command seek $argv)
    or return $status
    if test -n "$dir"; and test -d "$dir"
        cd -- $dir
    end
end
