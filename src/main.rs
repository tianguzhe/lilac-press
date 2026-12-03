mod batch;
mod ui;
mod webp_encoding;

use gpui::{
    AppContext, Application, Context, FocusHandle, KeyDownEvent, PathPromptOptions, Task,
    TitlebarOptions, Window, WindowBounds, WindowOptions, px, size,
};
use std::{collections::HashSet, path::PathBuf, time::Duration};

use batch::{Batch, Entry, FileResult, compress_batch, scan_paths};
use webp_encoding::{Mode, Quality};

const DEFAULT_MIN_SIZE_KB: u64 = 20;

#[derive(Clone, Copy)]
enum Picker {
    Files,
    Folder,
    Destination,
}

struct Compressor {
    entries: Vec<Entry>,
    output_dir: Option<PathBuf>,
    in_place: bool,
    threshold: String,
    threshold_focus: FocusHandle,
    threshold_caret_visible: bool,
    threshold_caret_task: Option<Task<()>>,
    replace_threshold: bool,
    perceptual_quality: Quality,
    busy: bool,
    message: String,
}

impl Compressor {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let threshold_focus = cx.focus_handle();
        cx.on_focus(&threshold_focus, window, Self::restart_threshold_caret)
            .detach();
        cx.on_blur(&threshold_focus, window, |view, _, cx| {
            view.threshold_caret_task = None;
            view.threshold_caret_visible = false;
            view.replace_threshold = false;
            cx.notify();
        })
        .detach();
        Self {
            entries: Vec::new(),
            output_dir: None,
            in_place: false,
            threshold: DEFAULT_MIN_SIZE_KB.to_string(),
            threshold_focus,
            threshold_caret_visible: false,
            threshold_caret_task: None,
            replace_threshold: false,
            perceptual_quality: Quality::Balanced,
            busy: false,
            message: String::new(),
        }
    }

    fn destination(&self) -> Option<PathBuf> {
        if self.in_place {
            return None;
        }
        self.output_dir.clone().or_else(|| {
            self.entries
                .first()?
                .path
                .parent()
                .map(|path| path.join("WebP"))
        })
    }

    fn pick(&self, picker: Picker, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: matches!(picker, Picker::Files),
            directories: !matches!(picker, Picker::Files),
            multiple: !matches!(picker, Picker::Destination),
            prompt: Some(
                match picker {
                    Picker::Files => "添加图片",
                    Picker::Folder => "添加文件夹",
                    Picker::Destination => "选择输出目录",
                }
                .into(),
            ),
        });

        cx.spawn(async move |view, cx| match paths.await {
            Ok(Ok(Some(paths))) => {
                let _ = view.update(cx, |view, cx| {
                    if matches!(picker, Picker::Destination) {
                        view.output_dir = paths.into_iter().next();
                        cx.notify();
                    } else {
                        view.add_paths(paths, cx);
                    }
                });
            }
            Ok(Err(error)) => {
                let _ = view.update(cx, |view, cx| {
                    view.message = format!("无法打开文件选择器：{error}");
                    cx.notify();
                });
            }
            _ => {}
        })
        .detach();
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.message = "正在读取文件…".into();
        cx.notify();
        let task = cx
            .background_executor()
            .spawn(async move { scan_paths(paths) });
        cx.spawn(async move |view, cx| {
            let (new_entries, inaccessible) = task.await;
            let _ = view.update(cx, |view, cx| {
                let mut existing: HashSet<_> = view
                    .entries
                    .iter()
                    .map(|entry| entry.path.clone())
                    .collect();
                let previous = view.entries.len();
                view.entries.extend(
                    new_entries
                        .into_iter()
                        .filter(|entry| existing.insert(entry.path.clone())),
                );
                let added = view.entries.len() - previous;
                view.busy = false;
                view.message = if inaccessible > 0 {
                    format!("新增 {added} 张 · {inaccessible} 个路径无法读取")
                } else if added == 0 {
                    "没有找到可添加的图片".into()
                } else {
                    String::new()
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn restart_threshold_caret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.threshold_caret_visible = true;
        let executor = cx.background_executor().clone();
        self.threshold_caret_task = Some(cx.spawn_in(window, async move |view, cx| {
            loop {
                executor.timer(Duration::from_millis(530)).await;
                let keep_blinking = view.update_in(cx, |view, window, cx| {
                    if !view.threshold_focus.is_focused(window) {
                        return false;
                    }
                    if window.is_window_active() && !view.busy {
                        view.threshold_caret_visible = !view.threshold_caret_visible;
                        cx.notify();
                    }
                    true
                });
                if !matches!(keep_blinking, Ok(true)) {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn edit_threshold(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        let key = &event.keystroke;
        match key.key.as_str() {
            "enter" | "escape" | "tab" => {
                if self.threshold.is_empty() {
                    self.threshold.push('0');
                }
                window.blur();
                cx.stop_propagation();
                cx.notify();
                return;
            }
            "a" if key.modifiers.platform || key.modifiers.control => self.replace_threshold = true,
            "backspace" | "delete" => {
                if self.replace_threshold {
                    self.threshold.clear();
                } else {
                    self.threshold.pop();
                }
                self.replace_threshold = false;
            }
            _ => {
                let Some(digit) = key.key_char.as_deref() else {
                    return;
                };
                if digit.len() != 1 || !digit.bytes().all(|byte| byte.is_ascii_digit()) {
                    return;
                }
                if self.replace_threshold || self.threshold == "0" {
                    self.threshold.clear();
                }
                self.replace_threshold = false;
                if self.threshold.len() < 9 {
                    self.threshold.push_str(digit);
                }
            }
        }
        cx.stop_propagation();
        self.restart_threshold_caret(window, cx);
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.entries.is_empty() {
            return;
        }
        let output_dir = self.destination().unwrap_or_else(|| PathBuf::from("."));
        let batch = Batch {
            files: self
                .entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect(),
            output_dir,
            in_place: self.in_place,
            min_size_bytes: self.threshold.parse::<u64>().unwrap_or_default() * 1024,
            perceptual_quality: self.perceptual_quality,
        };
        self.entries
            .iter_mut()
            .for_each(|entry| entry.result = None);
        self.busy = true;
        self.message = format!("正在处理 {} 张图片…", self.entries.len());
        cx.notify();

        let task = cx
            .background_executor()
            .spawn(async move { compress_batch(&batch) });
        cx.spawn(async move |view, cx| {
            let response = task.await;
            let _ = view.update(cx, |view, cx| {
                view.busy = false;
                for (entry, item) in view.entries.iter_mut().zip(response) {
                    entry.result = Some(item);
                }
                view.message.clear();
                cx.notify();
            });
        })
        .detach();
    }
}

fn format_bytes(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{:.1} KB", bytes as f64 / 1024.),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.),
    }
}

#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(main_thread) = MainThreadMarker::new() else {
        return;
    };
    let data = NSData::with_bytes(include_bytes!("../assets/AppIcon.png"));
    if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
        let application = NSApplication::sharedApplication(main_thread);
        // AppKit retains the image. The setter's non-null argument is required.
        unsafe { application.setApplicationIconImage(Some(&image)) };
    }
}

fn main() {
    Application::new().run(|cx| {
        #[cfg(target_os = "macos")]
        set_dock_icon();

        let bounds = WindowBounds::centered(size(px(1060.), px(660.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(bounds),
                window_min_size: Some(size(px(790.), px(505.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("图片压缩器".into()),
                    appears_transparent: cfg!(target_os = "macos"),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| Compressor::new(window, cx)),
        )
        .expect("无法创建 GPUI 窗口");
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}
