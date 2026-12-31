//! Giao diện dòng lệnh nhẹ (`zalux-r <subcommand>`) để điều khiển hồ sơ Zalux
//! đang chạy từ terminal hoặc các launcher như Look, Raycast, Alfred…
//!
//! Chạy thuần trên cơ chế IPC single-instance và registry hồ sơ sẵn có — không mở
//! cửa sổ GUI, không chạm vào dữ liệu mật khẩu/cookie, hỗ trợ Windows, macOS và Linux.

use serde::Serialize;

use crate::system::single_instance::{
    CliThreadSummary, ProfileIpcCmd, send_command_to_profile, send_open_thread_to_profile,
    send_query_to_profile,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliCommand {
    Show,
    Quit,
    Open { thread_id: String },
    Search { query: String, limit: usize, json: bool },
    Unread { limit: usize, json: bool },
    Status { json: bool },
    Help,
}

#[derive(Debug, Serialize)]
struct ProfileStatusJson {
    id: String,
    display_name: String,
    running: bool,
    pid: Option<u32>,
    unread: u32,
    in_call: bool,
}

/// Phân tích đối số sau `argv[0]`. Trả `Some(cmd)` khi người dùng gọi một lệnh CLI
/// ngắn (`zalux-r show`, `zalux-r open <id>`, `zalux-r status`, `zalux-r quit`, `zalux-r help`),
/// `None` khi khởi chạy bình thường ở chế độ GUI.
pub fn parse_args<I, S>(args: I) -> Option<Result<CliCommand, String>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter().map(|a| a.as_ref().to_string());
    let sub = iter.next()?;
    let rest: Vec<String> = iter.collect();
    Some(match sub.as_str() {
        "show" | "focus" | "s" => Ok(CliCommand::Show),
        "quit" | "stop" | "q" => Ok(CliCommand::Quit),
        "open" | "o" => match rest.first() {
            Some(id) if !id.trim().is_empty() && !id.starts_with('-') => Ok(CliCommand::Open {
                thread_id: id.trim().to_string(),
            }),
            _ => Err("Thiếu <id>. Ví dụ: `zalux-r open 123456789`".to_string()),
        },
        "search" | "find" => {
            let (limit, json, words) = parse_list_flags(&rest, 10);
            Ok(CliCommand::Search {
                query: words.join(" "),
                limit,
                json,
            })
        }
        "unread" | "u" => {
            let (limit, json, _) = parse_list_flags(&rest, 20);
            Ok(CliCommand::Unread { limit, json })
        }
        "status" | "st" => {
            let json = rest.iter().any(|a| a == "--json");
            Ok(CliCommand::Status { json })
        }
        "help" | "h" => Ok(CliCommand::Help),
        _ => return None,
    })
}

fn parse_list_flags(args: &[String], default_limit: usize) -> (usize, bool, Vec<String>) {
    let mut limit = default_limit;
    let mut json = false;
    let mut words = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--limit" | "-n" => {
                if let Some(n) = args.get(i + 1).and_then(|v| v.parse::<usize>().ok()) {
                    limit = n.clamp(1, 50);
                    i += 1;
                }
            }
            other => words.push(other.to_string()),
        }
        i += 1;
    }
    (limit, json, words)
}

fn display_and_pick(profile_id: &str, results: &[CliThreadSummary], json: bool) -> i32 {
    if json {
        match serde_json::to_string_pretty(results) {
            Ok(text) => {
                println!("{text}");
                return 0;
            }
            Err(err) => {
                eprintln!("Zalux: lỗi serialize JSON: {err}");
                return 1;
            }
        }
    }
    if results.is_empty() {
        println!("Không có cuộc trò chuyện phù hợp.");
        return 0;
    }
    for (idx, t) in results.iter().enumerate() {
        let label = if t.alias.trim().is_empty() {
            &t.name
        } else {
            &t.alias
        };
        let unread_tag = if t.unread > 0 {
            format!(" ({} chưa đọc)", t.unread)
        } else {
            String::new()
        };
        let preview = if t.preview.trim().is_empty() {
            String::new()
        } else {
            format!(" — {}", t.preview.trim())
        };
        println!(
            "{:>2}. [{}] {}{}{}",
            idx + 1,
            t.kind,
            label,
            unread_tag,
            preview
        );
    }
    use std::io::{self, Write as _};
    print!("Chọn số để mở (Enter để thoát): ");
    let _ = io::stdout().flush();
    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_err() {
        return 0;
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let Ok(choice) = trimmed.parse::<usize>() else {
        eprintln!("Lựa chọn không hợp lệ.");
        return 2;
    };
    let Some(target) = choice.checked_sub(1).and_then(|i| results.get(i)) else {
        eprintln!("Số ngoài danh sách.");
        return 2;
    };
    if send_open_thread_to_profile(profile_id, &target.id) {
        0
    } else {
        eprintln!("Zalux: không mở được hội thoại '{}'.", target.id);
        1
    }
}

fn print_help() {
    println!(
        "\
zalux-r — điều khiển Zalux đang chạy

CÁCH DÙNG:
  zalux-r show|s [--profile <id>]       Đưa cửa sổ Zalux lên trước
  zalux-r search|find <từ khóa>         Tìm người/nhóm và chọn để mở
  zalux-r unread|u [--limit N] [--json] Danh sách tin nhắn chưa đọc và chọn để mở
  zalux-r open|o <id>                   Mở thẳng một cuộc trò chuyện/nhóm
  zalux-r status|st [--json]            Xem trạng thái các hồ sơ (PID, chưa đọc, đang gọi)
  zalux-r quit|q [--profile <id>]       Đóng tiến trình Zalux đang chạy
  zalux-r help|h                        Hiển thị hướng dẫn này"
    );
}

fn run_status(json: bool) -> i32 {
    let root = match zalo_app::root_data_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("Zalux: không đọc được thư mục dữ liệu: {err}");
            return 1;
        }
    };
    let registry = zalo_app::profile::load_registry(&root);
    let live_statuses = zalo_app::profile::list_live_statuses(&root);
    let statuses: Vec<ProfileStatusJson> = registry
        .profiles
        .into_iter()
        .map(|entry| {
            let rt = live_statuses.iter().find(|s| s.profile_id == entry.id);
            let running = rt.is_some_and(|s| s.pid > 0);
            ProfileStatusJson {
                id: entry.id,
                display_name: if entry.display_name.is_empty() {
                    rt.map(|s| s.display_name.clone()).unwrap_or_default()
                } else {
                    entry.display_name
                },
                running,
                pid: rt.map(|s| s.pid).filter(|&p| p > 0),
                unread: rt.map(|s| s.unread).unwrap_or(0),
                in_call: rt.is_some_and(|s| s.in_call),
            }
        })
        .collect();

    if json {
        match serde_json::to_string_pretty(&statuses) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("Zalux: lỗi serialize JSON: {err}");
                return 1;
            }
        }
    } else if statuses.is_empty() {
        println!("Chưa có hồ sơ Zalux nào.");
    } else {
        for s in &statuses {
            let name = if s.display_name.is_empty() {
                "-"
            } else {
                &s.display_name
            };
            let state = match s.pid {
                Some(pid) => format!("đang chạy (pid {pid})"),
                None => "đã tắt".to_string(),
            };
            println!(
                "{}  {}  {}  unread={}  in_call={}",
                s.id, name, state, s.unread, s.in_call
            );
        }
    }
    0
}

/// Kiểm tra `std::env::args()` và thực thi ngay nếu là lời gọi `zalux-r cli ...`.
/// Trả `Some(exit_code)` để `main()` thoát sớm mà không khởi động GPUI.
pub fn maybe_run_from_args() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = parse_args(args)?;
    let cmd = match parsed {
        Ok(cmd) => cmd,
        Err(msg) => {
            eprintln!("Zalux: {msg}");
            return Some(2);
        }
    };

    let profile_id = zalo_app::profile::active_profile_id();
    let code = match cmd {
        CliCommand::Help => {
            print_help();
            0
        }
        CliCommand::Show => {
            if send_command_to_profile(profile_id, ProfileIpcCmd::Show) {
                0
            } else {
                eprintln!("Zalux: hồ sơ '{profile_id}' chưa chạy.");
                1
            }
        }
        CliCommand::Open { thread_id } => {
            if send_open_thread_to_profile(profile_id, &thread_id) {
                0
            } else {
                eprintln!("Zalux: không mở được hội thoại '{thread_id}' (hồ sơ '{profile_id}' chưa chạy hoặc id không hợp lệ).");
                1
            }
        }
        CliCommand::Search { query, limit, json } => {
            let line = format!("SEARCH {limit} {query}");
            match send_query_to_profile(profile_id, &line) {
                Ok(results) => display_and_pick(profile_id, &results, json),
                Err(err) => {
                    eprintln!("Zalux: {err}");
                    1
                }
            }
        }
        CliCommand::Unread { limit, json } => {
            let line = format!("UNREAD {limit}");
            match send_query_to_profile(profile_id, &line) {
                Ok(results) => display_and_pick(profile_id, &results, json),
                Err(err) => {
                    eprintln!("Zalux: {err}");
                    1
                }
            }
        }
        CliCommand::Quit => {
            if send_command_to_profile(profile_id, ProfileIpcCmd::Quit) {
                0
            } else {
                eprintln!("Zalux: hồ sơ '{profile_id}' chưa chạy.");
                1
            }
        }
        CliCommand::Status { json } => run_status(json),
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_ignores_gui_launches() {
        assert_eq!(parse_args(Vec::<String>::new()), None);
        assert_eq!(parse_args(["--minimized"]), None);
        assert_eq!(parse_args(["--profile", "work"]), None);
    }

    #[test]
    fn parse_args_handles_cli_subcommands() {
        assert_eq!(parse_args(["show"]), Some(Ok(CliCommand::Show)));
        assert_eq!(parse_args(["focus"]), Some(Ok(CliCommand::Show)));
        assert_eq!(parse_args(["s"]), Some(Ok(CliCommand::Show)));
        assert_eq!(parse_args(["quit"]), Some(Ok(CliCommand::Quit)));
        assert_eq!(parse_args(["stop"]), Some(Ok(CliCommand::Quit)));
        assert_eq!(parse_args(["q"]), Some(Ok(CliCommand::Quit)));
        assert_eq!(
            parse_args(["open", "123456789"]),
            Some(Ok(CliCommand::Open {
                thread_id: "123456789".to_string()
            }))
        );
        assert!(matches!(parse_args(["open"]), Some(Err(_))));
        assert_eq!(
            parse_args(["status"]),
            Some(Ok(CliCommand::Status { json: false }))
        );
        assert_eq!(
            parse_args(["st", "--json"]),
            Some(Ok(CliCommand::Status { json: true }))
        );
        assert_eq!(parse_args(["help"]), Some(Ok(CliCommand::Help)));
        assert_eq!(parse_args(["h"]), Some(Ok(CliCommand::Help)));
        assert_eq!(
            parse_args(["search", "nhom", "dev", "--limit", "5"]),
            Some(Ok(CliCommand::Search {
                query: "nhom dev".to_string(),
                limit: 5,
                json: false
            }))
        );
        assert_eq!(
            parse_args(["u", "--json"]),
            Some(Ok(CliCommand::Unread {
                limit: 20,
                json: true
            }))
        );
        assert_eq!(parse_args(["https://zalo.me/g/abc123"]), None);
    }
}
