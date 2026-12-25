use runner_qt_core::term::{Client, Launch, LOCAL_HOST};
use serde_json::Value;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

#[cfg(windows)]
mod console;

const HELP: &str = "\
runner-term · Runner 终端
  runner-term                              选择本机或远端会话
  runner-term --list                       列出本机和已配对节点
  runner-term --node local --list          列出本机会话及 ID
  runner-term --node <节点> [--session <ID 或唯一前缀>]
  runner-term --node <节点> --shell [--cwd <目录>]
  runner-term --node <节点> --new <runtime> [--cwd <目录>]

会话菜单：sh 或 pi，可跟目标节点的目录，例如 pi D:\\Code。
连接会接管终端。Ctrl+] 分离，Ctrl+C 发送给会话。";

#[derive(Default)]
struct Options {
    node: Option<String>,
    session: Option<String>,
    new: Option<String>,
    cwd: Option<String>,
    shell: bool,
    list: bool,
}

fn parse(mut args: impl Iterator<Item = String>) -> io::Result<Options> {
    let mut opt = Options::default();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--list" if !opt.list => opt.list = true,
            "--shell" if !opt.shell => opt.shell = true,
            "--node" | "--session" | "--new" | "--cwd" => {
                let value = args
                    .next()
                    .filter(|s| !s.starts_with('-') && !s.trim().is_empty())
                    .ok_or_else(|| io::Error::other(format!("{flag} 缺少参数")))?;
                let slot = match flag.as_str() {
                    "--node" => &mut opt.node,
                    "--session" => &mut opt.session,
                    "--cwd" => &mut opt.cwd,
                    _ => &mut opt.new,
                };
                if slot.replace(value).is_some() {
                    return Err(io::Error::other("参数重复"));
                }
            }
            _ => return Err(io::Error::other(format!("未知或重复参数：{flag}，请查看 --help"))),
        }
    }
    if [opt.list, opt.shell, opt.session.is_some(), opt.new.is_some()].into_iter().filter(|b| *b).count()
        > 1
    {
        return Err(io::Error::other("--list、--shell、--new 和 --session 只能选一个"));
    }
    if opt.cwd.is_some() && !opt.shell && opt.new.is_none() {
        return Err(io::Error::other("--cwd 仅适用于 --shell 或 --new"));
    }
    Ok(opt)
}

fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn prompt(label: &str) -> io::Result<String> {
    print!("{label} › ");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        return Ok("q".into());
    }
    Ok(line.trim().to_owned())
}

struct Item {
    id: String,
    name: String,
    detail: String,
    stopped: bool,
}

fn nodes(data: &Value) -> io::Result<Vec<Item>> {
    let mut rows = vec![Item {
        id: LOCAL_HOST.into(),
        name: "本机".into(),
        detail: "本地进程".into(),
        stopped: false,
    }];
    for host in data.as_array().ok_or_else(|| io::Error::other("节点列表格式不兼容"))? {
        if host["self"] == true || host["paired"] != true {
            continue;
        }
        let Some(id) =
            host["id"].as_str().filter(|s| !s.is_empty() && !s.contains(':') && *s != LOCAL_HOST)
        else {
            continue;
        };
        let online = host["online"] == true;
        rows.push(Item {
            id: id.into(),
            name: clean(host["name"].as_str().unwrap_or(id)),
            detail: if online { "在线" } else { "离线" }.into(),
            stopped: !online,
        });
    }
    rows.sort_by_key(|n| n.stopped);
    Ok(rows)
}

fn sessions(data: &Value) -> io::Result<Vec<Item>> {
    let mut rows = Vec::new();
    for (id, entry) in
        data["sessions"].as_object().ok_or_else(|| io::Error::other("会话列表格式不兼容"))?
    {
        let runtime =
            entry["runtime"].as_str().unwrap_or_else(|| entry["kind"].as_str().unwrap_or("agent"));
        let status = entry["status"].as_str().unwrap_or("unknown");
        rows.push(Item {
            id: id.clone(),
            name: clean(entry["title"].as_str().unwrap_or(id)),
            detail: clean(&format!("{runtime} · {status}")),
            stopped: matches!(status, "stopped" | "crashed"),
        });
    }
    rows.sort_by_key(|s| s.stopped);
    Ok(rows)
}

fn find<'a>(rows: &'a [Item], key: &str, by_name: bool) -> io::Result<&'a Item> {
    let normalized = key.replace(' ', "").to_ascii_lowercase();
    let mut matches = rows.iter().filter(|r| {
        (by_name && r.name.eq_ignore_ascii_case(key))
            || (!normalized.is_empty()
                && r.id.replace(' ', "").to_ascii_lowercase().starts_with(&normalized))
    });
    let item = matches.next().ok_or_else(|| io::Error::other("未找到匹配项，请用 --list 核对 ID"))?;
    if matches.next().is_some() {
        return Err(io::Error::other("匹配多项，请指定更完整的 ID"));
    }
    Ok(item)
}

fn show<'a>(rows: &'a [Item], query: &str) -> Vec<&'a Item> {
    let mut visible = Vec::new();
    for row in rows {
        let line = format!("{}  ·  {}  ·  {}", row.name, row.detail, clean(&row.id));
        if line.to_lowercase().contains(query) {
            visible.push(row);
            println!("  {:>2}   {line}", visible.len());
        }
    }
    visible
}

enum Choice<'a> {
    Pick(&'a Item),
    New(Launch, Option<String>),
    Quit,
}

fn shortcut(key: &str) -> Option<Choice<'static>> {
    let (command, rest) = key.split_once(char::is_whitespace).unwrap_or((key, ""));
    let (action, path) = match command {
        "sh" => (Launch::Shell, rest),
        "pi" => (Launch::Agent("pi".into()), rest),
        "+" if !rest.trim().is_empty() => {
            let rest = rest.trim();
            let (runtime, path) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            (Launch::Agent(runtime.to_owned()), path)
        }
        _ => return None,
    };
    let path = path.trim();
    let path = path.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(path);
    Some(Choice::New(action, (!path.is_empty()).then(|| path.to_owned())))
}

fn choose(rows: &[Item], allow_new: bool) -> io::Result<Choice<'_>> {
    let mut query = String::new();
    loop {
        let visible = show(rows, &query);
        if allow_new {
            println!("\n  sh [目录]  新建终端    pi [目录]  新建 pi    + codex  其他 Agent");
        }
        let key = prompt("\n输入序号或搜索词，回车重置，q 退出")?;
        if key.eq_ignore_ascii_case("q") {
            return Ok(Choice::Quit);
        }
        if allow_new {
            if let Some(action) = shortcut(&key) {
                return Ok(action);
            }
        }
        if let Ok(index) = key.parse::<usize>() {
            if let Some(row) = index.checked_sub(1).and_then(|i| visible.get(i)) {
                return Ok(Choice::Pick(row));
            }
            println!("序号超出范围");
        } else {
            query = key.to_lowercase();
        }
    }
}

fn run(opt: Options) -> io::Result<()> {
    if !(opt.list || io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Err(io::Error::other("请在交互式 Windows Terminal 中运行，或使用 --list"));
    }
    let mut client = Client::connect()?;
    let local = opt.node.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(LOCAL_HOST) || s == "本机");
    let directory = if local {
        Value::Array(vec![])
    } else {
        client.computers().unwrap_or_else(|e| {
            eprintln!("无法获取远端节点：{}", clean(&e.to_string()));
            Value::Array(vec![])
        })
    };
    let hosts = nodes(&directory)?;
    if hosts.is_empty() {
        return Err(io::Error::other("没有已配对的远端节点，请先在官方 Runner 中配对"));
    }
    let host = if let Some(key) = &opt.node {
        find(&hosts, key, true)?
    } else {
        println!("\nRunner  /  节点\n");
        if opt.list {
            show(&hosts, "");
            return Ok(());
        }
        let Choice::Pick(host) = choose(&hosts, false)? else { return Ok(()) };
        host
    };
    if host.stopped {
        return Err(io::Error::other("节点离线"));
    }

    let rows;
    let target = if opt.shell {
        Choice::New(Launch::Shell, opt.cwd)
    } else if let Some(runtime) = opt.new {
        Choice::New(Launch::Agent(runtime), opt.cwd)
    } else {
        println!("\nRunner  /  {}\n", host.name);
        rows = sessions(&client.overview(&host.id)?)?;
        if rows.is_empty() {
            println!("暂无会话。");
        }
        if opt.list {
            show(&rows, "");
            return Ok(());
        }
        if let Some(key) = &opt.session {
            Choice::Pick(find(&rows, key, false)?)
        } else {
            choose(&rows, true)?
        }
    };
    #[cfg(windows)]
    {
        let grid = console::size()?;
        let (session, title, fresh) = match target {
            Choice::Quit => return Ok(()),
            Choice::New(action, cwd) => {
                let label = match &action {
                    Launch::Agent(runtime) => runtime.clone(),
                    _ => "Shell".into(),
                };
                let title = match &cwd {
                    Some(dir) => format!("{label} · {dir}"),
                    None => label,
                };
                (client.start(&host.id, action, cwd.as_deref(), grid)?, title, true)
            }
            Choice::Pick(item) if item.stopped => {
                if !prompt(&format!("恢复已停止的「{}」？[y/N]", item.name))?.eq_ignore_ascii_case("y")
                {
                    return Ok(());
                }
                (
                    client.start(&host.id, Launch::Resume(item.id.clone()), None, grid)?,
                    item.name.clone(),
                    true,
                )
            }
            Choice::Pick(item) => (item.id.clone(), item.name.clone(), false),
        };
        // A starting program probes the terminal; taking its size over too
        // early turns the late reply into typed input (PS> [?61;…c).
        if fresh {
            client.settle(&host.id, &session, std::time::Duration::from_millis(1500))?;
        }
        println!("连接 {}  /  {}   ·   Ctrl+] 分离", host.name, clean(&session));
        let _mode = console::RawMode::enter()?;
        let terminal = console::Terminal::new(&clean(&format!("[{}] {}", host.name, title)))?;
        client.stream(&host.id, &session, io::stdin(), terminal, console::size)
    }
    #[cfg(not(windows))]
    Err(io::Error::other("交互终端仅支持 Windows"))
}

fn main() -> ExitCode {
    if std::env::args().skip(1).any(|s| s == "-h" || s == "--help") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    match parse(std::env::args().skip(1)).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("runner-term: {}", clean(&e.to_string()));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn direct_commands_are_exclusive() {
        let args = |s: &str| parse(s.split_whitespace().map(str::to_owned));
        assert_eq!(args("--node pc --session a123").unwrap().session.as_deref(), Some("a123"));
        assert!(args("--node --list").is_err());
        assert!(args("--shell --session ab").is_err());
        assert!(args("--list --new pi").is_err());
        assert!(args("--node one --node two").is_err());
        assert!(args("--session abc --cwd /tmp").is_err());
        assert_eq!(args(r"--new pi --cwd D:\Code").unwrap().cwd.as_deref(), Some(r"D:\Code"));
    }

    #[test]
    fn shortcuts_preserve_paths() {
        assert!(matches!(shortcut("pi"),Some(Choice::New(Launch::Agent(ref name),None)) if name=="pi"));
        assert!(matches!(shortcut("sh"), Some(Choice::New(Launch::Shell, None))));
        for (key, expected) in [
            (r"pi D:\Code", r"D:\Code"),
            ("sh /home/my code", "/home/my code"),
            (r#"pi "C:\my code""#, r"C:\my code"),
        ] {
            let Some(Choice::New(_, Some(cwd))) = shortcut(key) else { panic!() };
            assert_eq!(cwd, expected);
        }
        assert!(shortcut("pipeline").is_none());
        assert!(shortcut("shells").is_none());
    }

    #[test]
    fn local_first_and_unambiguous_selection() {
        let hosts = nodes(&json!([
            {"id":"self","self":true,"paired":true},
            {"id":"other","paired":false},
            {"id":"aa bb","paired":true,"name":"desk","online":false},
            {"id":"ab cd","paired":true,"name":"desk","online":true}
        ]))
        .unwrap();
        assert_eq!(hosts.len(), 3);
        assert_eq!(hosts[0].id, "local");
        assert_eq!(hosts[1].id, "ab cd");
        assert!(find(&hosts, "desk", true).is_err());
        assert_eq!(find(&hosts, "aab", true).unwrap().id, "aa bb");
        let rows = sessions(&json!({"sessions":{
            "123a":{"title":"same","kind":"shell","status":"stopped"},
            "123b":{"title":"same","kind":"chat","runtime":"pi","status":"idle"}
        }}))
        .unwrap();
        assert!(find(&rows, "123", false).is_err());
        assert_eq!(show(&rows, "pi")[0].id, "123b");
        assert!(find(&rows, "123a", false).unwrap().stopped);
        assert_eq!(clean("\x1b[2J\n"), " [2J ");
    }
}
