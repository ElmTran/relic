//! 获取其他应用里选中的文本：UI Automation 优先（不碰剪贴板），不支持时回退到 Ctrl+C。

use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, IUIAutomationTextPattern, UIA_TextPatternId};

use super::{clipboard, input};

/// UIA 调用可能卡在目标进程里，超过这个时间就当作这一次没读到
const UIA_TIMEOUT: Duration = Duration::from_millis(300);
/// 读不到时最多试几次、每次之间等多久。Chromium（含 WebView2）是被 UIA 问到才去构建无障碍树，
/// 刚启动的头一两次要么没有 TextPattern、要么选区还是空的，等一会再读就有了
const UIA_ATTEMPTS: usize = 3;
const UIA_RETRY_DELAY: Duration = Duration::from_millis(120);
/// Ctrl+C 之后等剪贴板变化的时间
const COPY_TIMEOUT: Duration = Duration::from_millis(300);

#[derive(Debug)]
pub enum Via {
    Uia,
    Clipboard,
}

/// 一次 UIA 读取的结果
#[derive(Debug, PartialEq, Clone)]
enum Read {
    /// 焦点元素支持 TextPattern，这是选区内容（可能为空）
    Text(String),
    /// 焦点元素不支持 TextPattern，或读取出错
    Unsupported,
    /// 超过 UIA_TIMEOUT 没有返回
    Timeout,
}

/// 重试完的结论
#[derive(Debug, PartialEq)]
enum Outcome {
    Text(String),
    /// UIA 能用，但确实没有选中的文字
    Empty,
    /// UIA 不可用或不作答
    Unavailable,
}

/// 返回选中的文本（可能为空）和取到它的方式。
/// allow_copy=false 时不回退到 Ctrl+C（终端里 Ctrl+C 是中断）
pub fn get(owner: isize, allow_copy: bool) -> (String, Via) {
    match read_selection(uia_with_timeout, || std::thread::sleep(UIA_RETRY_DELAY)) {
        Outcome::Text(text) => (text, Via::Uia),
        // UIA 能用、只是选区为空时，以 UIA 为准，不回退：
        // VS Code 等编辑器没选中时按 Ctrl+C 会复制整行
        Outcome::Empty => (String::new(), Via::Uia),
        Outcome::Unavailable if allow_copy => (via_clipboard(owner).unwrap_or_default(), Via::Clipboard),
        Outcome::Unavailable => (String::new(), Via::Uia),
    }
}

/// 读到非空文字就返回；为空的读数和超时都可能是无障碍树还没建好，等一会再试；
/// 明确不支持 TextPattern 就不浪费时间，直接交给回退方案
fn read_selection(mut read: impl FnMut() -> Read, mut pause: impl FnMut()) -> Outcome {
    let mut supported = false;
    for attempt in 0..UIA_ATTEMPTS {
        let retriable = match read() {
            Read::Text(text) if !text.trim().is_empty() => return Outcome::Text(text),
            Read::Text(_) => {
                supported = true;
                true
            }
            Read::Timeout => true,
            Read::Unsupported => false,
        };
        if !retriable {
            break;
        }
        if attempt + 1 < UIA_ATTEMPTS {
            pause();
        }
    }
    if supported { Outcome::Empty } else { Outcome::Unavailable }
}

fn uia_with_timeout() -> Read {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(uia_selection());
    });
    match rx.recv_timeout(UIA_TIMEOUT) {
        Ok(Some(text)) => Read::Text(text),
        Ok(None) => Read::Unsupported,
        Err(_) => Read::Timeout,
    }
}

/// Some(text)：焦点元素支持 TextPattern（text 可能为空）；None：不支持或出错
fn uia_selection() -> Option<String> {
    unsafe {
        let inited = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let result = (|| -> windows::core::Result<String> {
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let element = uia.GetFocusedElement()?;
            let pattern: IUIAutomationTextPattern = element.GetCurrentPatternAs(UIA_TextPatternId)?;
            let ranges = pattern.GetSelection()?;
            let mut text = String::new();
            for i in 0..ranges.Length()? {
                text.push_str(&ranges.GetElement(i)?.GetText(-1)?.to_string());
            }
            Ok(text)
        })();
        if inited {
            CoUninitialize();
        }
        result.ok()
    }
}

/// 回退方案：快照剪贴板 → 等修饰键松开 → Ctrl+C → 等序列号变化 → 读文本 → 恢复快照
fn via_clipboard(owner: isize) -> Option<String> {
    let snapshot = clipboard::snapshot(owner).ok();
    input::wait_modifiers_released(Duration::from_secs(1));

    let before = clipboard::sequence();
    input::ctrl_c();
    let start = Instant::now();
    let changed = loop {
        if clipboard::sequence() != before {
            break true;
        }
        if start.elapsed() > COPY_TIMEOUT {
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if !changed {
        return None; // 没有选中内容，剪贴板没动，不用恢复
    }
    // 目标程序可能分几次写入，稍等一下再读
    std::thread::sleep(Duration::from_millis(20));
    let text = clipboard::get_text(owner);
    if let Some(snapshot) = snapshot {
        let _ = clipboard::restore(owner, &snapshot);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用脚本化的读取结果跑一遍重试策略，返回结论、读取次数和等待次数
    fn run(reads: Vec<Read>) -> (Outcome, usize, usize) {
        let mut reads = reads.into_iter();
        let mut count = 0;
        let mut pauses = 0;
        let outcome = read_selection(
            || {
                count += 1;
                reads.next().expect("读取次数超出脚本")
            },
            || pauses += 1,
        );
        (outcome, count, pauses)
    }

    #[test]
    fn 读到文字就直接返回() {
        assert_eq!(run(vec![Read::Text("hello".into())]), (Outcome::Text("hello".into()), 1, 0));
    }

    #[test]
    fn 第一次为空时重试后拿到文字() {
        assert_eq!(
            run(vec![Read::Text(String::new()), Read::Text("hello".into())]),
            (Outcome::Text("hello".into()), 2, 1)
        );
    }

    #[test]
    fn 第一次超时后重试后拿到文字() {
        assert_eq!(
            run(vec![Read::Timeout, Read::Text("hello".into())]),
            (Outcome::Text("hello".into()), 2, 1)
        );
    }

    #[test]
    fn 都是空白也算没有文字() {
        assert_eq!(run(vec![Read::Text(" \n ".into()), Read::Text("hi".into())]).0, Outcome::Text("hi".into()));
    }

    #[test]
    fn 一直读不到文字就是空选区() {
        let empty = || Read::Text(String::new());
        assert_eq!(run(vec![empty(), empty(), empty()]), (Outcome::Empty, UIA_ATTEMPTS, UIA_ATTEMPTS - 1));
    }

    #[test]
    fn 一直超时就当作不可用() {
        assert_eq!(run(vec![Read::Timeout; UIA_ATTEMPTS]), (Outcome::Unavailable, UIA_ATTEMPTS, UIA_ATTEMPTS - 1));
    }

    #[test]
    fn 不支持时不重试() {
        assert_eq!(run(vec![Read::Unsupported]), (Outcome::Unavailable, 1, 0));
    }

    #[test]
    fn 超时之后明确不支持也立刻放弃() {
        assert_eq!(run(vec![Read::Timeout, Read::Unsupported]), (Outcome::Unavailable, 2, 1));
    }

    #[test]
    fn 有支持但没选区时不再回退到剪贴板() {
        // 第一次为空、之后明确不支持：已经确认过 UIA 能用，以"没选中"为准
        assert_eq!(run(vec![Read::Text(String::new()), Read::Unsupported]), (Outcome::Empty, 2, 1));
    }
}
