use super::*;

use Shell::{Auto, Bash, PowerShell};

/// (shell, command, expected rule, expected ds command)
const FLAGGED: &[(Shell, &str, &str, &str)] = &[
    // find
    (Bash, "find / -name '*.log'", "find", "ds search '*.log' --in / --agent"),
    (Bash, "find / -name \"*.log\" 2>/dev/null", "find", "ds search '*.log' --in / --agent"),
    (Bash, "find . -type f | wc -l", "find", "ds search type:file -n 1 --agent"),
    (Bash, "find . -type f | xargs ls -l | sort -k5 -rn | head", "find", "ds search type:file --sort size --agent"),
    (Bash, "find /var/log -name '*.gz' -mtime +30", "find", "ds search '*.gz modified:>30d' --in /var/log --agent"),
    (Bash, "find ~ -size +100M -type f", "find", "ds search 'size:>100mb' --in ~ --files --agent"),
    (Bash, "find . -name node_modules -type d", "find", "ds search 'exact:node_modules type:dir' --agent"),
    (Bash, "find . -name '*.rs' -o -name '*.toml'", "find", "ds search '*.rs | *.toml' --agent"),
    (Bash, "find . -mtime -7 -type f", "find", "ds search 'modified:<7d' --files --agent"),
    (Bash, "find .", "find", "ds tree . -d 3 --agent"),
    (Bash, "sudo find / -iname '*.iso'", "find", "ds search '*.iso' --in / --agent"),
    (Bash, "time find / -type f", "find", "ds search type:file --in / --agent"),
    (Bash, "cd /tmp && find . -type f -size +1G", "find", "ds search 'size:>1gb' --files --agent"),
    (Bash, "find / -type f -name '*.bak' | head -20", "find", "ds search '*.bak' --in / --files -n 20 --agent"),
    (Bash, "find . -path '*/target/*' -prune -o -name '*.rs' -print", "find", "ds search '*.rs !path:target' --agent"),
    (Bash, "find . -type f -exec md5sum {} + | sort | uniq -d -w32", "find", "ds dupes . --agent"),
    (Bash, "find /srv -type f -exec ls -l {} \\; | sort -k5 -n", "find", "ds search type:file --in /srv --sort size --agent"),
    (Bash, "find . -newermt 2025-01-01 -type f", "find", "ds search 'modified:>=2025-01-01' --files --agent"),
    (Bash, "find . -empty -type f", "find", "ds search size:empty --files --agent"),
    // ls -R, tree, dir /s
    (Bash, "ls -R", "ls-recursive", "ds tree . -d 3 --agent"),
    (Bash, "ls -laR /usr", "ls-recursive", "ds tree /usr -d 3 --agent"),
    (Bash, "ls --recursive src", "ls-recursive", "ds tree src -d 3 --agent"),
    (Bash, "tree", "tree", "ds tree . -d 3 --agent"),
    (Bash, "tree -a /usr/lib", "tree", "ds tree /usr/lib -d 3 --agent"),
    (Bash, "tree -L 4 src", "tree", "ds tree src -d 4 --agent"),
    (PowerShell, "tree /f", "tree", "ds tree . -d 3 --agent"),
    (PowerShell, "tree C:\\Users /a", "tree", "ds tree 'C:\\Users' -d 3 --agent"),
    (Auto, "dir /s", "dir-s", "ds tree . -d 3 --agent"),
    (Auto, "dir /s /b C:\\Users\\x\\*.log", "dir-s", "ds search '*.log' --in 'C:\\Users\\x' --agent"),
    (Auto, "dir C:\\ /s /b", "dir-s", "ds tree 'C:\\' -d 3 --agent"),
    (Auto, "cmd /c dir /s/b", "dir-s", "ds tree . -d 3 --agent"),
    (Auto, "where /r C:\\ notepad.exe", "where-r", "ds search notepad.exe --in 'C:\\' --agent"),
    // du
    (Bash, "du -sh *", "du", "ds top . --dirs -n 20 --agent"),
    (Bash, "du -a /var | sort -rn | head -20", "du", "ds top /var --files -n 20 --agent"),
    (Bash, "du -h --max-depth=1 /home/user", "du", "ds top /home/user --dirs -n 20 --agent"),
    (Bash, "du -d 2 .", "du", "ds top . --dirs -n 20 --agent"),
    (Bash, "du -sh /", "du", "ds top / --dirs -n 20 --agent"),
    (Bash, "du -h", "du", "ds top . --dirs -n 20 --agent"),
    (Bash, "du -sh /var/*", "du", "ds top /var --dirs -n 20 --agent"),
    (Bash, "du -sk ~", "du", "ds top ~ --dirs -n 20 --agent"),
    // PowerShell
    (PowerShell, "Get-ChildItem -Recurse", "gci-recurse", "ds tree . -d 3 --agent"),
    (PowerShell, "Get-ChildItem C:\\Users -Recurse -Filter *.log", "gci-recurse", "ds search '*.log' --in 'C:\\Users' --agent"),
    (PowerShell, "gci -r | Measure-Object -Property Length -Sum", "gci-recurse", "ds top . -n 20 --agent"),
    (
        PowerShell,
        "Get-ChildItem -Path D:\\ -Recurse -File | Sort-Object Length -Descending | Select-Object -First 10",
        "gci-recurse",
        "ds top 'D:\\' --files -n 10 --agent",
    ),
    (
        PowerShell,
        "ls -Recurse | Where-Object { $_.LastWriteTime -gt (Get-Date).AddDays(-7) }",
        "gci-recurse",
        "ds search 'modified:<7d' --agent",
    ),
    (
        PowerShell,
        "dir -Recurse -Include *.tmp,*.bak C:\\Temp",
        "gci-recurse",
        "ds search '*.tmp | *.bak' --in 'C:\\Temp' --agent",
    ),
    (PowerShell, "(Get-ChildItem -Recurse | Measure-Object).Count", "gci-recurse", "ds search type:file -n 1 --agent"),
    (PowerShell, "Get-ChildItem -Recurse -Directory", "gci-recurse", "ds search type:dir --agent"),
    (PowerShell, "Get-ChildItem -Recurse | Get-FileHash | Group-Object Hash", "gci-recurse", "ds dupes . --agent"),
    (
        PowerShell,
        "$files = Get-ChildItem C:\\ -Recurse -ErrorAction SilentlyContinue",
        "gci-recurse",
        "ds tree 'C:\\' -d 3 --agent",
    ),
    (PowerShell, "cd src; Get-ChildItem -Recurse -Filter *.cs", "gci-recurse", "ds search '*.cs' --agent"),
    (PowerShell, "ls -r C:\\", "gci-recurse", "ds tree 'C:\\' -d 3 --agent"),
    (PowerShell, "gci -Recurse -Depth 5", "gci-recurse", "ds tree . -d 3 --agent"),
    (PowerShell, "foreach ($f in Get-ChildItem -Recurse -File) { $f.Length }", "gci-recurse", "ds tree . -d 3 --agent"),
    (Bash, "ls -Recurse", "gci-recurse", "ds tree . -d 3 --agent"),
    // rg / fd / dedicated tools / wrappers
    (Bash, "rg --files /", "rg-files", "ds search type:file --in / --agent"),
    (Bash, "rg --files -g '*.rs' ~", "rg-files", "ds search '*.rs' --in ~ --files --agent"),
    (Bash, "fd -e log . /", "fd", "ds search ext:log --in / --agent"),
    (Bash, "fd config /home/me", "fd", "ds search config --in /home/me --agent"),
    (Bash, "ncdu /", "disk-usage-tool", "ds top / --dirs -n 20 --agent"),
    (Bash, "fdupes -r ~/Pictures", "dupes-tool", "ds dupes ~/Pictures --agent"),
    (Bash, "bash -c \"find / -name core\"", "find", "ds search exact:core --in / --agent"),
    (Bash, "powershell -NoProfile -Command \"gci -r\"", "gci-recurse", "ds tree . -d 3 --agent"),
    (Bash, "wsl -d Ubuntu -e find / -name x", "find", "ds search exact:x --in / --agent"),
    (PowerShell, "wsl -d Ubuntu -e bash -lc 'du -sh /usr/*'", "du", "ds top /usr --dirs -n 20 --agent"),
];

const CHEAP: &[(Shell, &str)] = &[
    // one directory
    (Bash, "ls"),
    (Bash, "ls -la"),
    (Bash, "ls -lh /var/log"),
    (Bash, "ls -r"), // Bash: reverse order, not recursive
    (Bash, "ls src | wc -l"),
    (PowerShell, "Get-ChildItem"),
    (PowerShell, "Get-ChildItem C:\\Users"),
    (PowerShell, "gci -Force"),
    (PowerShell, "ls -Force"),
    (PowerShell, "Get-ChildItem -Recurse:$false"),
    (PowerShell, "Get-ChildItem -Recurse -Depth 1"),
    (Auto, "dir"),
    (Auto, "dir C:\\"),
    // bounded finds
    (Bash, "find . -maxdepth 1 -type f"),
    (Bash, "find . -maxdepth 1 -type d"),
    (Bash, "find . -maxdepth 2 -name x"),
    (Bash, "find / -maxdepth 1"),
    (Bash, "find . -name x -maxdepth 2"),
    (Bash, "git ls-files"),
    (Bash, "git ls-files | xargs wc -l"),
    (Bash, "git status"),
    // single-folder sizes
    (Bash, "du -sh node_modules"),
    (Bash, "du -sh ."),
    (Bash, "du -s file.txt"),
    (Bash, "du -sh ~/proj"),
    (Bash, "du -sh /var/log/syslog"),
    (Bash, "df -h"),
    // content search stays with rg
    (Bash, "rg foo"),
    (Bash, "rg -n 'TODO' src"),
    (Bash, "rg pattern /"),
    (Bash, "grep -r foo ."),
    (Bash, "grep -rl foo /"),
    (PowerShell, "Get-ChildItem -Recurse | Select-String foo"),
    (Bash, "find . -name '*.rs' | xargs grep foo"),
    // narrow roots for rg / fd, tree depth
    (Bash, "rg --files"),
    (Bash, "rg --files src"),
    (Bash, "rg --files /home/me/proj"),
    (Bash, "fd foo"),
    (Bash, "fd foo src"),
    (Bash, "fd -e rs"),
    (Bash, "tree -L 1"),
    (Bash, "tree -L 2 src"),
    (Bash, "tree -d -L 2"),
    // already index-backed
    (Bash, "locate foo"),
    (Bash, "mdfind foo"),
    (Auto, "es.exe foo"),
    // changes files: ds is read-only
    (Bash, "find . -name '*.tmp' -delete"),
    (Bash, "find . -name '*.o' -exec rm {} +"),
    (Bash, "find . -type f | xargs rm"),
    (Bash, "find . -type f | while read f; do rm \"$f\"; done"),
    (PowerShell, "Get-ChildItem -Recurse | Remove-Item"),
    (PowerShell, "Get-ChildItem -Recurse -Filter *.tmp | Remove-Item -Force"),
    // not file listing at all
    (PowerShell, "find \"text\" file.txt"),
    (PowerShell, "find /v /c \"\" file.txt"),
    (Bash, "echo find / -name x"),
    (Bash, "grep -r \"find / -name\" docs/"),
    (Bash, "man find"),
    (Bash, "cargo build"),
    (Bash, "npm test"),
    (Bash, "ds search '*.log' --agent"),
    (Bash, "ds top --agent"),
    (PowerShell, "Get-Content a.txt"),
    (PowerShell, "Get-Volume"),
    (Bash, "smartctl -a /dev/sda"),
    (Bash, ""),
    (Bash, "   "),
    (Bash, "# find / -name x"),
];

#[test]
fn flagged_commands_get_the_right_ds_command() {
    let mut bad = Vec::new();
    for (shell, cmd, rule, ds) in FLAGGED {
        match classify(cmd, *shell) {
            Some(s) if s.rule == *rule && s.ds == *ds => {}
            other => bad.push(format!("{shell:?} `{cmd}`\n   want {rule}: {ds}\n   got  {other:?}")),
        }
    }
    assert!(bad.is_empty(), "{} mismatches:\n{}", bad.len(), bad.join("\n"));
}

#[test]
fn cheap_commands_are_never_flagged() {
    let mut bad = Vec::new();
    for (shell, cmd) in CHEAP {
        if let Some(s) = classify(cmd, *shell) {
            bad.push(format!("{shell:?} `{cmd}` -> {s:?}"));
        }
    }
    assert!(bad.is_empty(), "false positives:\n{}", bad.join("\n"));
}

#[test]
fn table_is_big_enough() {
    assert!(FLAGGED.len() + CHEAP.len() >= 100, "{}", FLAGGED.len() + CHEAP.len());
    assert!(FLAGGED.len() >= 40);
    assert!(CHEAP.len() >= 40);
}

#[test]
fn every_flagged_ds_command_is_a_known_ds_subcommand() {
    for (shell, cmd, _, _) in FLAGGED {
        let s = classify(cmd, *shell).unwrap();
        let mut w = s.ds.split_whitespace();
        assert_eq!(w.next(), Some("ds"));
        assert!(matches!(w.next(), Some("search" | "top" | "tree" | "dupes")), "{}", s.ds);
        assert!(s.ds.ends_with("--agent"), "{}", s.ds);
    }
}

#[test]
fn message_names_the_command() {
    let s = classify("find / -name x", Bash).unwrap();
    let m = s.message();
    assert!(m.contains("`ds search exact:x --in / --agent`"), "{m}");
    assert!(m.contains("rg"));
}

#[test]
fn first_expensive_statement_wins() {
    let s = classify("ls; du -sh *; find / -name x", Bash).unwrap();
    assert_eq!(s.rule, "du");
}

#[test]
fn broad_roots() {
    for p in ["/", "~", "~/", "$HOME", "/usr", "C:\\", "c:", "D:/", "/mnt/c", "/mnt/c/Users", "/home/me", "C:\\Users", ".."] {
        assert!(is_broad_root(p), "{p}");
    }
    for p in [".", "src", "/home/me/proj", "/usr/lib", "C:\\dev", "/mnt/c/dev", "~/proj", ""] {
        assert!(!is_broad_root(p), "{p}");
    }
}

#[test]
fn lexer_handles_quotes_redirects_and_comments() {
    let st = lex("find / -name 'a b' 2>&1 > out.txt # find more", Bash);
    let words: Vec<&str> = st[0].stages[0].iter().map(|t| t.text.as_str()).collect();
    assert_eq!(words, ["find", "/", "-name", "a b"]);
    let st = lex("a | b && c; d || e\nf", Bash);
    assert_eq!(st.len(), 5);
    assert_eq!(st[0].stages.len(), 2);
    let st = lex("gci -Path 'it''s' `n", PowerShell);
    assert_eq!(st[0].stages[0][2].text, "it's");
}
