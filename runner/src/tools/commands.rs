//! Which `bash` commands need no question, and what "always allow" covers.
//!
//! Both are decided from the command text alone, before the shell sees it, so both lean towards
//! asking: anything this code does not fully understand is not free and has no "always".

/// Commands that run without asking when they are used alone, chained with `;`, `&&` or `||`, or
/// piped into each other. `find`, `sed`, `node`, `python` and `grep` only in the narrow forms
/// `find_ok`, `sed_ok`, `free_stage` and `grep_ok` accept.
/// They only look, or only make a folder in the working directory; paths must stay below the
/// working directory, except that `ls` may list any path (see [`is_free`]).
pub const FREE_COMMANDS: &[&str] = &[
    "ls", "cd", "pwd", "echo", "mkdir", "sleep", "pgrep", "cat", "head", "tail", "wc", "du",
    "grep", "find", "sed", "sort", "uniq", "printf", "node", "python", "python3", "git", "which",
    "diff", "cmp", "stat", "basename", "dirname", "cut", "nl", "tr", "ps", "env",
];

/// Commands whose job is to run other commands (or code). "Always allow" is never offered for
/// them, because it would allow everything.
const RUNS_OTHER_COMMANDS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "fish", "ksh", "env", "sudo", "doas", "su", "xargs", "find", ".",
    "eval", "exec", "nohup", "time", "timeout", "watch", "nice", "ionice", "setsid", "stdbuf",
    "command", "builtin", "source", "python", "python2", "python3", "node", "deno", "bun", "perl",
    "ruby", "php", "lua", "awk", "gawk", "sed", "ssh", "npx", "uv", "pipx",
];

/// Characters that give a shell more power than "run this one program": substitution, pipes,
/// redirects, subshells, background, escapes, history and braces.
const SHELL_CONTROL: &[char] = &[
    ';', '&', '|', '<', '>', '$', '`', '(', ')', '{', '}', '\\', '\n', '\r', '!',
];

/// Whether the whole command line may run without asking: every command in it, joined by `;`,
/// `&&`, `||` or a pipe `|`, must be one of the looking commands below. Paths must stay inside
/// the working directory, except for paths given to `ls`, which only lists names and metadata
/// and never reads file contents. A relative `cd` (including `cd ../..`) is itself free, but
/// once a `cd` climbs above the working directory, path operands after it still ask: the latch
/// below never unsets within the line, so `cd ..; cat file` cannot sneak a read past the gate.
/// This is a textual check, not a sandbox: symlinks and shell expansions can resolve outside.
pub fn is_free(command: &str) -> bool {
    let Some(stages) = stages(command) else {
        return false;
    };
    if stages.is_empty() {
        return false;
    }
    let (mut depth, mut escaped) = (0i32, false);
    stages.iter().all(|words| {
        let ok = free_stage(words, escaped);
        if ok && words.first().map(String::as_str) == Some("cd") {
            depth = cd_depth(depth, &words[1]);
            escaped = escaped || depth < 0;
        }
        ok
    })
}

/// How far below the working directory a `cd` operand lands, counting components only
/// (`..` climbs one level, any other component descends one; the names are not tracked).
fn cd_depth(depth: i32, dir: &str) -> i32 {
    dir.split('/').fold(depth, |d, piece| match piece {
        "" | "." => d,
        ".." => d - 1,
        _ => d + 1,
    })
}

/// Whether the command may run in a subagent: [`is_free`], and nothing that makes a folder.
pub fn is_looking(command: &str) -> bool {
    is_free(command)
        && stages(command).is_some_and(|stages| {
            stages
                .iter()
                .all(|words| words.first().map(String::as_str) != Some("mkdir"))
        })
}

/// Splits a command line into its commands, each a list of words with the quotes taken off.
/// `None` when anything is in it that this code does not fully understand: substitution,
/// variables, escapes, redirects other than `2>&1` and `2>/dev/null`, `&`, subshells, braces, an
/// unclosed quote, control characters. Inside single quotes anything goes (the shell does not
/// look); inside double quotes `$`, backtick, `!` and a backslash that escapes are refused.
fn stages(command: &str) -> Option<Vec<Vec<String>>> {
    let mut stages: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    // A word has started even if it is empty (`""`).
    let mut started = false;
    // The word had a quote in it, or a `<`/`>` outside quotes.
    let mut quoted = false;
    let mut redirect_chars = false;
    // The last thing was `|`, `&&` or `||`, which still needs a command after it.
    let mut dangling = false;
    let mut chars = command.trim().chars().peekable();

    fn end_word(
        words: &mut Vec<String>,
        word: &mut String,
        started: &mut bool,
        quoted: &mut bool,
        redirect_chars: &mut bool,
    ) -> bool {
        if *started {
            let finished = std::mem::take(word);
            if *redirect_chars {
                // Only these two redirects are allowed, and only written bare.
                let bare = !*quoted && matches!(finished.as_str(), "2>&1" | "2>/dev/null");
                if !bare {
                    return false;
                }
            } else {
                words.push(finished);
            }
        }
        *started = false;
        *quoted = false;
        *redirect_chars = false;
        true
    }

    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                started = true;
                dangling = false;
                quoted = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        other => word.push(other),
                    }
                }
            }
            '"' => {
                started = true;
                dangling = false;
                quoted = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        // A backslash before an ordinary character stays as it is (`\|` in a
                        // pattern); before `$`, a backtick, `"` or another backslash it escapes.
                        '\\' => match chars.peek() {
                            Some('$' | '`' | '"' | '\\') | None => return None,
                            Some(next) if next.is_control() => return None,
                            Some(_) => word.push('\\'),
                        },
                        '$' | '`' | '!' => return None,
                        other if other.is_control() => return None,
                        other => word.push(other),
                    }
                }
            }
            c if c.is_whitespace() && !c.is_control() => {
                if !end_word(
                    &mut words,
                    &mut word,
                    &mut started,
                    &mut quoted,
                    &mut redirect_chars,
                ) {
                    return None;
                }
            }
            '&' if redirect_chars && word.ends_with('>') => word.push('&'),
            ';' | '|' | '&' => {
                if !end_word(
                    &mut words,
                    &mut word,
                    &mut started,
                    &mut quoted,
                    &mut redirect_chars,
                ) {
                    return None;
                }
                // `&&`, `||` are joiners like `;` and a lone `|` is a pipe; a lone `&` is not allowed.
                match (c, chars.peek()) {
                    ('&', Some('&')) | ('|', Some('|')) => {
                        chars.next();
                    }
                    ('&', _) => return None,
                    _ => {}
                }
                dangling = c != ';';
                if !words.is_empty() {
                    stages.push(std::mem::take(&mut words));
                } else if c != ';' || stages.is_empty() {
                    // `ls ;; x`, a leading joiner or `ls | | x` is not a command line we understand.
                    return None;
                }
            }
            '<' | '>' => {
                started = true;
                dangling = false;
                redirect_chars = true;
                word.push(c);
            }
            '$' | '`' | '(' | ')' | '{' | '}' | '\\' | '!' => return None,
            c if c.is_control() => return None,
            other => {
                started = true;
                dangling = false;
                word.push(other);
            }
        }
    }
    if !end_word(
        &mut words,
        &mut word,
        &mut started,
        &mut quoted,
        &mut redirect_chars,
    ) {
        return None;
    }
    if !words.is_empty() {
        stages.push(words);
    } else if dangling {
        return None;
    }
    Some(stages)
}

/// One command with its words: is it a looking command used in a looking way?
fn free_stage(words: &[String], escaped: bool) -> bool {
    let Some((name, args)) = words.split_first() else {
        return false;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match name.as_str() {
        // Listing only ever shows names and metadata, so any path it names is free.
        "ls" => true,
        "cat" | "head" | "wc" | "mkdir" | "du" | "diff" | "cmp" | "stat" | "basename"
        | "dirname" | "cut" | "nl" | "ps" => args.iter().all(|a| path_at(a, escaped)),
        "tail" => tail_ok(&args, escaped),
        // Reads standard input only: its words are characters, not paths.
        "tr" => args.iter().all(|a| !a.starts_with('/') || a.len() == 1),
        // A bare `cd` goes to $HOME and `cd -` to the old directory: both leave the folder.
        // A relative `cd` is navigation only; [`is_free`] latches path checks after one that
        // climbs above the working directory.
        "cd" => {
            matches!(args.as_slice(), [dir] if !dir.is_empty() && !dir.starts_with(['-', '/', '~']))
        }
        "pwd" => args.iter().all(|a| matches!(*a, "-L" | "-P")),
        "echo" | "pgrep" | "printf" => true,
        // Bare only: any argument would run a command (`env FOO=1 rm x`).
        "env" => args.is_empty(),
        // Looks a program name up: `-v`/`-V` followed by one or more plain names (no path, no flag).
        // `command` stays out of FREE_COMMANDS and in RUNS_OTHER_COMMANDS, so "always" is exact-only.
        "command" => {
            args.len() >= 2
                && matches!(args[0], "-v" | "-V")
                && args[1..]
                    .iter()
                    .all(|name| !name.is_empty() && !name.starts_with('-') && !name.contains('/'))
        }
        // Looks a program name up on PATH: plain names, no flags, and never a path.
        "which" => !args.is_empty() && args.iter().all(|a| !a.starts_with('-') && !a.contains('/')),
        "sort" => sort_ok(&args, escaped),
        "uniq" => {
            // A second path would be the file it writes to.
            args.iter()
                .filter(|a| **a == "-" || !a.starts_with('-'))
                .count()
                <= 1
                && args.iter().all(|a| path_at(a, escaped))
        }
        "sleep" => {
            args.len() == 1
                && !args[0].is_empty()
                && args[0].chars().all(|c| c.is_ascii_digit() || c == '.')
        }
        "python" | "python3" => args.len() == 1 && matches!(args[0], "--version" | "-V"),
        "node" => match args.as_slice() {
            ["--version" | "-v"] => true,
            ["--check" | "-c", file] => !file.starts_with('-') && path_at(file, escaped),
            _ => false,
        },
        "grep" => grep_ok(&args, escaped),
        "git" => git_ok(&args, escaped),
        "find" => find_ok(&args, escaped),
        "sed" => sed_ok(&args, escaped),
        _ => false,
    }
}

/// `grep` reads: the first argument that is not a flag is the pattern (anything), the rest are
/// paths. Flags that read patterns or exclusions from a file are refused.
fn grep_ok(args: &[&str], escaped: bool) -> bool {
    let mut pattern_seen = false;
    for arg in args {
        if let Some(long) = arg.strip_prefix("--") {
            // `--reg` and `--exclude-f` are accepted by grep as short forms of these.
            if long.starts_with("file") || long.starts_with("exclude-f") || long.starts_with("reg")
            {
                return false;
            }
            if !path_at(arg, escaped) {
                return false;
            }
        } else if let Some(cluster) = arg.strip_prefix('-')
            && !cluster.is_empty()
        {
            // With -e the pattern is given, so the first word after it would be a file.
            if cluster.contains('f') || cluster.contains('e') || !path_at(arg, escaped) {
                return false;
            }
        } else if !pattern_seen {
            pattern_seen = true;
        } else if !path_at(arg, escaped) {
            return false;
        }
    }
    true
}

/// `git` only as `git status|log|diff|show|ls-files|blame|rev-parse|check-ignore ...` (and `remote -v`, `branch -a`) straight after the name (no `-c` or `-C` before
/// the subcommand), which read the repository. Flags that write a file or run a program are
/// refused, and every path must stay below the working directory.
fn git_ok(args: &[&str], escaped: bool) -> bool {
    const REFUSED: &[&str] = &[
        "output",
        "ext-diff",
        "textconv",
        "open-files-in-pager",
        "exec",
        "no-index",
        "pager",
        "git-dir",
        "work-tree",
    ];
    let [sub, rest @ ..] = args else {
        return false;
    };
    // Listing remotes and branches: nothing that adds, renames or deletes one.
    match *sub {
        "remote" => return rest.is_empty() || rest == ["-v"],
        "branch" => {
            return rest
                .iter()
                .all(|a| matches!(*a, "-a" | "-r" | "-v" | "-vv" | "--list" | "--all"));
        }
        _ => {}
    }
    if !matches!(
        *sub,
        "status" | "log" | "diff" | "show" | "ls-files" | "blame" | "rev-parse" | "check-ignore"
    ) {
        return false;
    }
    rest.iter().all(|arg| {
        if let Some(long) = arg.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            !REFUSED.contains(&name) && path_at(arg, escaped)
        } else if let Some(cluster) = arg.strip_prefix('-')
            && !cluster.is_empty()
        {
            // `-O<file>` reads an order file; `-c` before the subcommand is not reached here.
            !cluster.starts_with('O') && path_at(arg, escaped)
        } else {
            path_at(arg, escaped)
        }
    })
}

/// `sort` reads and prints; the flags that write a file or run a program are refused.
fn sort_ok(args: &[&str], escaped: bool) -> bool {
    args.iter().all(|arg| {
        if let Some(long) = arg.strip_prefix("--") {
            // GNU sort takes any unique prefix of a long option, so `--o` is `--output`.
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            let writes = [
                "output",
                "compress-program",
                "files0-from",
                "temporary-directory",
            ]
            .iter()
            .any(|full| !name.is_empty() && full.starts_with(name));
            !writes && path_at(arg, escaped)
        } else if let Some(cluster) = arg.strip_prefix('-')
            && !cluster.is_empty()
        {
            !cluster.contains('o') && !cluster.contains('T') && path_at(arg, escaped)
        } else {
            path_at(arg, escaped)
        }
    })
}

/// `find` lists: the actions that run, delete or write are refused, and every word must stay
/// below the working directory.
fn find_ok(args: &[&str], escaped: bool) -> bool {
    const ACTIONS: &[&str] = &[
        "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf", "-fls",
    ];
    args.iter()
        .all(|a| !ACTIONS.contains(a) && path_at(a, escaped))
}

/// `tail` prints the end of a file and ends, unless it follows one (`-f`/`-F`/`--follow`),
/// which never ends on its own. Any `f` or `F` in a short-flag cluster (`-fn 5`) refuses too,
/// as do `--follow`/`--retry` in any abbreviated long form.
fn tail_ok(args: &[&str], escaped: bool) -> bool {
    args.iter().all(|arg| {
        if let Some(long) = arg.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            let follows =
                !name.is_empty() && ("follow".starts_with(name) || "retry".starts_with(name));
            !follows && path_at(arg, escaped)
        } else if arg.starts_with('-') && arg.len() > 1 {
            !arg[1..].chars().any(|c| matches!(c, 'f' | 'F')) && path_at(arg, escaped)
        } else {
            path_at(arg, escaped)
        }
    })
}

/// `sed` only as `sed -n '<addr[,addr]>p' [files]`, which prints lines and edits nothing.
/// An address is a line number, `$`, or `/regex/`. The regex is scanned to the first unescaped
/// `/` (`\/` stays inside); brackets are not interpreted, so `sed -n '/[/]p'` is cut early and
/// refused. Asking when sed would not is safe; our scan must never end later than sed's
/// (e.g. `/x/;e id/` must not be read as one regex), so anything after the closing `p` refuses.
fn sed_ok(args: &[&str], escaped: bool) -> bool {
    let ["-n", script, files @ ..] = args else {
        return false;
    };
    // A word starting with `-` is a flag (`-e`, `-i`, `-f`), not a file.
    if !files
        .iter()
        .all(|f| !f.starts_with('-') && path_at(f, escaped))
    {
        return false;
    }
    let Some(rest) = sed_addr(script) else {
        return false;
    };
    let rest = match rest.strip_prefix(',') {
        Some(after_comma) => {
            let Some(after) = sed_addr(after_comma) else {
                return false;
            };
            after
        }
        None => rest,
    };
    rest == "p"
}

/// One `sed` address at the start of `rest`: line number, `$`, or `/regex/` up to the first
/// unescaped `/`. Returns what follows the address, or `None` when there is no whole address
/// (an empty or unclosed regex refuses, so the command asks).
fn sed_addr(rest: &str) -> Option<&str> {
    if let Some(regex) = rest.strip_prefix('/') {
        let mut chars = regex.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => {
                    chars.next()?;
                }
                '/' if i != 0 => return Some(&regex[i + 1..]),
                '/' => return None,
                c if c.is_control() => return None,
                _ => {}
            }
        }
        return None;
    }
    if let Some(after) = rest.strip_prefix('$') {
        return Some(after);
    }
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        None
    } else {
        Some(&rest[digits..])
    }
}

/// [`path_ok`], plus the escape latch from [`is_free`]: after a `cd` above the working
/// directory, a plain path operand names a file out there, so it asks (flags still pass).
fn path_at(token: &str, escaped: bool) -> bool {
    !(escaped && !token.starts_with('-')) && path_ok(token)
}

/// A flag, or a path that is relative and does not climb out of the working directory.
fn path_ok(token: &str) -> bool {
    // Even a leading `-` can be a file operand after `--`.
    if token.split('/').any(|piece| piece == "..") {
        return false;
    }
    if token.starts_with('-') {
        // `--dir=/etc` names a path too.
        return token
            .split_once('=')
            .is_none_or(|(_, value)| path_ok(value));
    }
    let bare = token.trim_matches(|c| c == '"' || c == '\'');
    !bare.starts_with('/') && !bare.starts_with('~') && !bare.split('/').any(|piece| piece == "..")
}

/// For a command that may be remembered with "always": the key the permission is stored under and
/// what to call it on screen.
///
/// One plain program with plain, in-directory arguments is remembered as the program (`git ...`).
/// Anything else (a program that runs other commands, a chain, a pipe, a redirect, or an outside
/// path) is remembered as this exact command line only.
pub fn always_for(command: &str) -> Option<(String, String)> {
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    let name = command.split_whitespace().next()?;
    let plain = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'));
    let simple = !command
        .chars()
        .any(|c| SHELL_CONTROL.contains(&c) || c.is_control());
    let inside = stages(command).is_some_and(|stages| {
        stages
            .iter()
            .all(|words| words.iter().skip(1).all(|word| path_ok(word)))
    });
    if simple && plain && inside && !RUNS_OTHER_COMMANDS.contains(&name) {
        return Some((format!("bash:{name}"), format!("`{name}` commands")));
    }
    Some((format!("bash-exact:{command}"), exact_label(command)))
}

/// "this exact command: `...`", the first line of it cut to fit a screen line.
fn exact_label(command: &str) -> String {
    const SHOWN: usize = 50;
    let first = command.lines().next().unwrap_or("");
    let mut shown: String = first.chars().take(SHOWN).collect();
    if first.chars().count() > SHOWN || command.lines().nth(1).is_some() {
        shown.push_str("...");
    }
    format!("this exact command (`{shown}`)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn more_reading_commands_from_the_subagent_logs_are_free_and_the_writing_forms_are_not() {
        for command in [
            "diff -u a.txt b.txt",
            "diff -r old new | head",
            "cmp a b",
            "stat a.txt",
            "basename src/a.rs",
            "cut -d: -f1 a.txt | sort | uniq",
            "tr a-z A-Z",
            "nl a.txt",
            "git remote -v",
            "git remote",
            "git branch -a",
            "git ls-files src",
            "git blame a.txt",
            "git rev-parse --show-toplevel",
            "git check-ignore -v data/requests.db",
            "ls -la .gitignore 2>&1; git check-ignore -v a.db 2>&1",
            "which python3 node 2>/dev/null",
            "which chromium chromium-browser google-chrome 2>/dev/null; ls",
        ] {
            assert!(is_free(command), "{command}");
        }
        for command in [
            "diff /etc/passwd a",
            "cmp ../x a",
            "git remote add x http://h",
            "git remote remove origin",
            "git branch -D old",
            "git branch new",
            "git rev-parse --git-dir",
            "git -C . remote -v",
            "cut -d: -f1 /etc/passwd",
            "git check-ignore -v ../x",
            "which",
            "which -a python3",
            "which /usr/bin/python3",
        ] {
            assert!(!is_free(command), "{command}");
        }
    }

    #[test]
    fn the_commands_from_the_logs_that_only_look_are_free() {
        for command in [
            "ls",
            "ls -a",
            "ls -la",
            "ls -R a b",
            "cd src",
            "cd sub",
            "pwd",
            "mkdir -p counter",
            "mkdir -p src/demo",
            "python3 --version 2>&1; python --version 2>&1",
            "pgrep -af \"server.py\" || echo \"NOT RUNNING\"",
            "ls -la; echo \"---\"; cat count.txt",
            "ls && echo hi",
            "sleep 1.5",
            "ls;",
            "  ls  ",
            "cat a.txt 2>/dev/null",
            "ls -la camera-store 2>/dev/null || find . -maxdepth 3 -iname \"*camera*\" | head",
            "ls -la; echo \"---\"; find . -not -path \"*/node_modules/*\" -not -path '*/.git/*' | head -50",
            "grep -rn \"color-scheme\\|prefers\" camera-store/style.css | head",
            "grep -n \"a;b\" index.html",
            "grep -n 'x|y' a.txt b.txt | wc -l",
            "cd camera-store && node --check script.js && echo \"JS OK\"",
            "node --version 2>/dev/null; python3 --version 2>/dev/null",
            "sed -n '185,215p' index.html",
            "sed -n 5p index.html",
            "sed -n '10,$p' a.txt",
            "du -sh .",
            "du -sh src/* | tail -3",
            "cat a.txt 2>&1 | head -5",
            "grep -o 'id=\"[^\"]*\"' index.html | sort -u | uniq -d",
            "printf \"%s\\n\" hi",
            "git status",
            "git status --short",
            "git log --oneline -5",
            "git diff HEAD~1 -- src/main.rs",
            "git show HEAD:src/main.rs | head -20",
            "git diff --stat 2>&1 | tail -3",
            "sort -u a.txt | uniq -",
            "cat a.txt | uniq -c",
            "grep -n pat a.txt",
            "sort --reverse a.txt",
        ] {
            assert!(is_free(command), "should be free: {command:?}");
        }
    }

    #[test]
    fn anything_that_changes_or_runs_more_asks() {
        for command in [
            "git",
            "git commit -m x",
            "git push",
            "git checkout main",
            "git branch -D x",
            "git stash",
            "git -c core.pager=sh log",
            "git -C /etc status",
            "git diff --output=out.txt",
            "git log --output out",
            "git diff --ext-diff",
            "git diff --no-index /etc/passwd x",
            "git diff -Oorder.txt",
            "git show /etc/passwd",
            "git diff ../other",
            "",
            "   ",
            "rm -rf x",
            "rm -rf __pycache__ && echo \"removed\"; ls",
            "python3 server.py",
            "python3 -c 'print(1)'",
            "python3 --version --help",
            "ls > out.txt",
            "ls >> out.txt",
            "cat < in.txt",
            "ls &",
            "ls & rm x",
            "ls $(rm x)",
            "ls `rm x`",
            "echo $HOME",
            "cd \"$(pwd)\" && ls",
            "ls; rm x",
            "ls && curl http://x",
            "ls\nrm x",
            "ls \"unclosed",
            "ls (",
            "ls ${x}",
            "ls 2>out",
            "sleep 1; sleep",
            "sleep abc",
            "pwd extra",
            "LS",
            "ls\\ x",
            "ls | | cat",
            "| ls",
            "ls |",
            "cat a | rm x",
            "echo hi | sh",
            "sort -o out.txt in.txt",
            "sort -uo out.txt in.txt",
            "sort --output=x y",
            "sort -T /tmp x",
            "sort --compress-program=sh x",
            "uniq in.txt out.txt",
            "sort /etc/passwd",
            "ls 2>/dev/nullx",
            "ls 2>&1x",
            "ls >&2",
            "find . -name x -delete",
            "find . -exec rm {} ;",
            "find . -name x -fprint out.txt",
            "find / -name x",
            "find . -path /etc/x",
            "sed -i 's/a/b/' x",
            "sed -n '1p;w out' x",
            "sed -n 'w out' x",
            "sed 's/a/b/' x",
            "sed -n 1,2p /etc/passwd",
            "grep -f patterns x",
            "grep -rnf patterns x",
            "grep --file=patterns x",
            "grep --exclude-from=/etc/x pat .",
            "grep x /etc/passwd",
            "grep x ../secret",
            "grep \"a\\\"b\" x",
            "grep \"$HOME\" x",
            "node script.js",
            "node -e 'x'",
            "node --check /etc/x.js",
            "node --check --require=./pre.js",
            "node --check --import=./x.mjs",
            "sed -n 1p -e 'e touch pwned' g",
            "sed -n 1p -i f",
            "sed -n 1p --in-place f",
            "sed -n 1p --expression=w\\ x g",
            "cd",
            "cd -",
            "cd && cat .ssh/id_rsa",
            "cd; ls -a",
            "cd -P src",
            "grep -e. /etc/hostname",
            "grep -ex /etc/passwd",
            "grep -r -e. ~/.ssh",
            "grep --regexp=x /etc/passwd",
            "grep --reg=x /etc/passwd",
            "grep --exclude-f=/etc/x pat .",
            "sort --o=s2 s",
            "sort --ou=x s",
            "sort --co=sh x",
            "sort --t=/tmp x",
            "echo x | uniq - out.txt",
            ". ./x.sh",
            "du /",
            "grep 'unclosed x",
            "echo 'a' 'b",
        ] {
            assert!(!is_free(command), "should ask: {command:?}");
        }
    }

    #[test]
    fn paths_must_stay_below_the_working_directory() {
        for command in [
            "cd /tmp",
            "cd ~",
            "cd ~/x",
            "cat ../secret",
            "cat a/../../b",
            "mkdir -p /tmp/x",
            "head -n 3 \"/etc/passwd\"",
            "cat ok.txt /etc/passwd",
        ] {
            assert!(!is_free(command), "should ask: {command:?}");
        }
        assert!(is_free("cat ./a/b.txt"));
        assert!(is_free("ls -- dir"));
        assert!(is_free("ls a..b"));
        assert!(is_free("grep -rn 'a/b' src docs"));
        assert!(is_free("echo 'quoted | ; & > < $ ` stay literal'"));
    }

    #[test]
    fn always_covers_one_plain_program() {
        assert_eq!(
            always_for("pytest -q tests/"),
            Some(("bash:pytest".to_owned(), "`pytest` commands".to_owned()))
        );
        assert_eq!(
            always_for("  rg foo src").map(|k| k.0),
            Some("bash:rg".to_owned())
        );
        assert_eq!(
            always_for("git status").map(|k| k.0),
            Some("bash:git".to_owned())
        );
    }

    #[test]
    fn always_for_a_command_that_could_allow_too_much_covers_that_exact_line_only() {
        for command in [
            "bash -c 'rm x'",
            "sh script.sh",
            "env FOO=1 rm x",
            "sudo ls",
            "xargs rm",
            "find . -delete",
            "python3 x.py",
            "ls | wc",
            "ls; rm x",
            "make && make install",
            "FOO=bar ls",
            "./run.sh",
            "/bin/rm x",
            "echo $(rm x)",
            "ls > x",
            ". ./x.sh",
        ] {
            let (id, label) = always_for(command).unwrap_or_else(|| panic!("{command:?}"));
            assert_eq!(id, format!("bash-exact:{command}"), "{command:?}");
            assert!(label.starts_with("this exact command ("), "{label}");
        }
        // The same words with other arguments are a different command.
        assert_ne!(always_for("python3 a.py"), always_for("python3 b.py"));
        assert_eq!(always_for("python3 a.py"), always_for("  python3 a.py "));
        assert_eq!(always_for(""), None);
        assert_eq!(always_for("   "), None);
    }

    #[test]
    fn sed_regex_addresses_are_free_and_writing_forms_ask() {
        for command in [
            "sed -n '/^function validate/,/^}/p' restaurant/script.js",
            "sed -n '/POST the request form/,$p' pastry/script.js",
            "sed -n '/a\\/b/p' a.txt",
        ] {
            assert!(is_free(command), "should be free: {command:?}");
        }
        for command in [
            "sed -n '/x/;e id/p' a",
            "sed -n '/x/w out/p' a",
            "sed -n '/x/r /etc/passwd/p' a",
            "sed -n '/x' a",
            "sed -n '/x/p' /etc/passwd",
            "sed -n '/[/]p' a.txt",
        ] {
            assert!(!is_free(command), "should ask: {command:?}");
        }
    }

    #[test]
    fn tail_that_only_prints_the_end_is_free_and_following_forms_ask() {
        for command in [
            "tail -40 log",
            "tail -n 40 log",
            "tail log",
            "head -n 5 log",
        ] {
            assert!(is_free(command), "should be free: {command:?}");
        }
        for command in [
            "tail -f log",
            "tail -F log",
            "tail --follow log",
            "tail --follow=name log",
            "tail --follow=descriptor log",
            "tail --retry log",
            "tail -fn 5 log",
        ] {
            assert!(!is_free(command), "should ask: {command:?}");
        }
    }

    #[test]
    fn ps_bare_env_and_command_dash_v_are_free_and_running_forms_ask() {
        for command in [
            "ps",
            "ps aux",
            "ps -ef",
            "env",
            "command -v node npm chromium",
            "command -V cargo",
        ] {
            assert!(is_free(command), "should be free: {command:?}");
        }
        for command in [
            "ps /etc/passwd",
            "env sh",
            "env -i sh",
            "env FOO=1 rm x",
            "command sh",
            "command -v /etc/passwd",
            "command -v -a node",
            "command",
        ] {
            assert!(!is_free(command), "should ask: {command:?}");
        }
        // `command` runs the lookup it is given, so "always" covers this exact line only.
        let (id, _) = always_for("command -v node").expect("an always key");
        assert_eq!(id, "bash-exact:command -v node");
    }

    #[test]
    fn read_only_forms_from_the_logs_are_free_and_the_following_ones_are_not() {
        // The rows not already in the per-step tables above: the piped form from the logs,
        // the numeric range, and the sed flag forms that must keep asking.
        for command in [
            "sed -n '/<\\/form>/,$p' pastry/index.html | head -20",
            "sed -n 1,40p a.txt",
        ] {
            assert!(is_free(command), "should be free: {command:?}");
        }
        for command in ["sed -e 's/a/b/' x", "sed -f s.sed x", "sed -i 's/a/b/' x"] {
            assert!(!is_free(command), "should ask: {command:?}");
        }
    }

    #[test]
    fn relative_cd_is_free_but_paths_after_climbing_out_still_ask() {
        for command in [
            "cd ..",
            "cd ../..; ls",
            "cd ../..; echo done",
            "cd sub; pwd",
            "cd ..; ls /etc",
        ] {
            assert!(is_free(command), "should be free: {command:?}");
        }
        for command in [
            // Reading a file by a plain relative name from above the folder must not sneak past.
            "cd ..; cat Cargo.toml",
            "cd ../..; cat src/Cargo.toml",
            "cd ..; cd sub; cat file.txt",
            "cd sub; cat ../secret",
            "cd /tmp; ls",
            "cd ~; ls",
        ] {
            assert!(!is_free(command), "should ask: {command:?}");
        }
    }

    #[test]
    fn listings_are_free_but_outside_file_reads_still_ask() {
        for command in [
            "ls ..",
            "ls -la .. 2>&1 | head -40; echo ---; ls Chat.toml 2>&1; cat Chat.toml 2>/dev/null | head -40",
            "ls ../other",
            "ls /",
            "ls /etc",
            "ls ~",
            "ls --color=/etc/x",
        ] {
            assert!(is_free(command), "should be free: {command:?}");
        }
        for command in [
            "cat ../secret",
            "cat /etc/passwd",
            "cat -- -/../../secret",
            "grep pattern -- -/../../x",
            "sort -- -/../../secret",
            "git show -- -/../../secret",
            "head -n 3 ../secret",
            "ls ..; cat ../secret",
            "ls ..; rm file",
            "ls .. && curl https://example.test",
            "ls ../ > output",
        ] {
            assert!(!is_free(command), "should ask: {command:?}");
        }
    }

    #[test]
    fn outside_path_approvals_cover_only_the_exact_command() {
        for command in [
            "cat ../secret",
            "cat /etc/passwd",
            "cat '../secret'",
            "head -n 3 ../secret",
            "grep pattern ../secret",
            "cat --file=/etc/passwd",
            "cat -- -/../../secret",
        ] {
            let (id, label) = always_for(command).unwrap();
            assert_eq!(id, format!("bash-exact:{command}"), "{command:?}");
            assert!(label.starts_with("this exact command ("), "{label}");
        }
        assert_eq!(always_for("cat local").unwrap().0, "bash:cat");
    }

    #[cfg(unix)]
    #[test]
    fn outside_read_always_is_exact_and_lasts_only_for_the_session() {
        use crate::tools::{Answer, Approver, Ask, Bash, DEFAULT_TIMEOUT, Mode, Tool, shared_mode};
        use std::sync::{Arc, Mutex};

        struct Recorder(Arc<Mutex<Vec<String>>>);
        impl Approver for Recorder {
            fn approve(&self, ask: &Ask) -> Answer {
                self.0.lock().unwrap().push(ask.detail.to_owned());
                Answer::Always
            }
        }

        let dir = crate::tools::testutil::Scratch::new("outside-read-approval");
        let cwd = dir.path().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(dir.path().join("one"), "first").unwrap();
        std::fs::write(dir.path().join("two"), "second").unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let approval = shared_mode(Mode::Manual);
        let tool = Bash::new(&cwd, DEFAULT_TIMEOUT, Box::new(Recorder(Arc::clone(&seen))))
            .with_approval(approval.clone());
        let run = |command: &str| tool.run(&serde_json::json!({ "command": command }).to_string());

        assert!(run("ls ..").contains("workspace"));
        assert!(seen.lock().unwrap().is_empty());
        assert!(run("cat ../one").contains("first"));
        assert!(run("cat ../one").contains("first"));
        assert!(run("cat ../two").contains("second"));
        assert_eq!(*seen.lock().unwrap(), ["cat ../one", "cat ../two"]);
        assert_eq!(approval.forget_always(), 2);
        assert!(run("cat ../one").contains("first"));
        assert_eq!(seen.lock().unwrap().len(), 3);

        let new_session = Bash::new(&cwd, DEFAULT_TIMEOUT, Box::new(Recorder(Arc::clone(&seen))));
        assert!(
            new_session
                .run(&serde_json::json!({ "command": "cat ../one" }).to_string())
                .contains("first")
        );
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn the_exact_label_shows_one_short_line() {
        let long = format!("python3 -c \"{}\"", "x".repeat(200));
        let (_, label) = always_for(&long).unwrap();
        assert!(label.chars().count() < 100, "{label}");
        assert!(label.contains("...`"), "{label}");
        let (_, label) = always_for("cat > a <<'EOF'\nbody\nEOF").unwrap();
        assert_eq!(label, "this exact command (`cat > a <<'EOF'...`)");
        assert!(!label.contains('\n'));
    }
}
