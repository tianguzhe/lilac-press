#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod batch;
mod path_import;
mod ui;
mod webp_encoding;

use gpui::{
    AppContext, Application, Context, FocusHandle, KeyDownEvent, PathPromptOptions, Task,
    TitlebarOptions, Window, WindowBounds, WindowOptions, px, size,
};
use std::{
    collections::{HashSet, VecDeque},
    future::poll_fn,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Poll, Waker},
    time::Duration,
};

use batch::{Batch, Entry, FileResult, compress_batch_stream, scan_paths};
use ui::BatchStats;
use webp_encoding::{Mode, Quality};

const DEFAULT_MIN_SIZE_KB: u64 = 20;

#[derive(Clone, Copy)]
enum Picker {
    Files,
    Folder,
    Destination,
}

struct StreamState<T> {
    items: VecDeque<T>,
    closed: bool,
    waker: Option<Waker>,
}

struct StreamSender<T> {
    state: Arc<Mutex<StreamState<T>>>,
}

impl<T> StreamSender<T> {
    fn send(&self, item: T) {
        let waker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.items.push_back(item);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> Drop for StreamSender<T> {
    fn drop(&mut self) {
        let waker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

struct StreamReceiver<T> {
    state: Arc<Mutex<StreamState<T>>>,
}

impl<T> StreamReceiver<T> {
    async fn recv_batch(&self) -> Option<Vec<T>> {
        poll_fn(|cx| {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.items.is_empty() {
                return Poll::Ready(Some(state.items.drain(..).collect()));
            }
            if state.closed {
                return Poll::Ready(None);
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

fn stream_channel<T>() -> (StreamSender<T>, StreamReceiver<T>) {
    let state = Arc::new(Mutex::new(StreamState {
        items: VecDeque::new(),
        closed: false,
        waker: None,
    }));
    (
        StreamSender {
            state: Arc::clone(&state),
        },
        StreamReceiver { state },
    )
}

struct Compressor {
    entries: Vec<Entry>,
    total_bytes: u64,
    stats: BatchStats,
    output_dir: Option<PathBuf>,
    checked_destination: Option<PathBuf>,
    destination_exists: bool,
    destination_check_task: Option<Task<()>>,
    in_place: bool,
    threshold: String,
    threshold_focus: FocusHandle,
    threshold_caret_visible: bool,
    threshold_caret_task: Option<Task<()>>,
    replace_threshold: bool,
    perceptual_quality: Quality,
    busy: bool,
    cancel: Option<Arc<AtomicBool>>,
    cancelling: bool,
    processed_count: usize,
    total_to_process: usize,
    message: String,
}

impl Drop for Compressor {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }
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
            if view.threshold.is_empty() {
                view.threshold.push('0');
            }
            cx.notify();
        })
        .detach();
        Self {
            entries: Vec::new(),
            total_bytes: 0,
            stats: BatchStats::default(),
            output_dir: None,
            checked_destination: None,
            destination_exists: false,
            destination_check_task: None,
            in_place: false,
            threshold: DEFAULT_MIN_SIZE_KB.to_string(),
            threshold_focus,
            threshold_caret_visible: false,
            threshold_caret_task: None,
            replace_threshold: false,
            perceptual_quality: Quality::Balanced,
            busy: false,
            cancel: None,
            cancelling: false,
            processed_count: 0,
            total_to_process: 0,
            message: String::new(),
        }
    }

    fn refresh_summary(&mut self) {
        self.total_bytes = self.entries.iter().map(|entry| entry.bytes).sum();
        self.stats = BatchStats::from_entries(&self.entries);
    }

    fn refresh_destination_exists(&mut self, cx: &mut Context<Self>) {
        let Some(destination) = self.destination() else {
            self.destination_check_task = None;
            self.checked_destination = None;
            self.destination_exists = false;
            return;
        };
        if self.checked_destination.as_ref() != Some(&destination) {
            self.destination_exists = false;
        }
        let check = cx
            .background_executor()
            .spawn(async move { (destination.clone(), destination.is_dir()) });
        self.destination_check_task = Some(cx.spawn(async move |view, cx| {
            let (checked_dir, exists) = check.await;
            let _ = view.update(cx, |view, cx| {
                if view.destination().as_ref() == Some(&checked_dir) {
                    let changed = view.checked_destination.as_ref() != Some(&checked_dir)
                        || view.destination_exists != exists;
                    view.checked_destination = Some(checked_dir);
                    view.destination_exists = exists;
                    if changed {
                        cx.notify();
                    }
                }
            });
        }));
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
                    if view.busy {
                        return;
                    }
                    if matches!(picker, Picker::Destination) {
                        view.output_dir = paths.into_iter().next();
                        view.checked_destination = None;
                        view.destination_exists = false;
                        view.refresh_destination_exists(cx);
                        cx.notify();
                    } else {
                        view.add_paths(paths, 0, cx);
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

    fn paste_paths(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            self.message = "请先复制文件或文件夹的完整路径".into();
            cx.notify();
            return;
        };
        let (paths, unrecognized) = path_import::clipboard_paths(&text);
        if paths.is_empty() {
            self.message = "剪贴板中没有可识别的本机路径".into();
            cx.notify();
            return;
        }
        self.add_paths(paths, unrecognized, cx);
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>, unrecognized: usize, cx: &mut Context<Self>) {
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
                view.refresh_summary();
                view.refresh_destination_exists(cx);
                view.message = if inaccessible > 0 {
                    format!("新增 {added} 张 · {inaccessible} 个路径无法读取")
                } else if added == 0 {
                    "没有找到可添加的图片".into()
                } else {
                    String::new()
                };
                if unrecognized > 0 {
                    if view.message.is_empty() {
                        view.message = format!("新增 {added} 张");
                    }
                    view.message
                        .push_str(&format!(" · {unrecognized} 行路径无法识别"));
                }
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
            "v" if key.modifiers.platform || key.modifiers.control => {
                if let Some(item) = cx.read_from_clipboard()
                    && let Some(text) = item.text()
                {
                    let digits: String =
                        text.chars().filter(char::is_ascii_digit).take(9).collect();
                    if !digits.is_empty() {
                        let normalized = digits.trim_start_matches('0');
                        self.threshold = if normalized.is_empty() {
                            "0".to_string()
                        } else {
                            normalized.to_string()
                        };
                        self.replace_threshold = false;
                    }
                }
            }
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
        let total = batch.files.len();
        self.entries
            .iter_mut()
            .for_each(|entry| entry.result = None);
        self.refresh_summary();
        let cancel = Arc::new(AtomicBool::new(false));
        self.busy = true;
        self.cancel = Some(Arc::clone(&cancel));
        self.cancelling = false;
        self.processed_count = 0;
        self.total_to_process = total;
        self.message = format!("正在处理 0 / {total}…");
        cx.notify();

        let in_place = batch.in_place;
        let (sender, receiver) = stream_channel();
        let worker_cancel = Arc::clone(&cancel);
        cx.background_executor()
            .spawn(async move {
                compress_batch_stream(&batch, &worker_cancel, |index, item| {
                    sender.send((index, item));
                });
            })
            .detach();
        cx.spawn(async move |view, cx| {
            while let Some(updates) = receiver.recv_batch().await {
                let updated = view.update(cx, |view, cx| {
                    for (index, item) in updates {
                        if let Some(entry) = view.entries.get_mut(index) {
                            if in_place
                                && let FileResult::Processed {
                                    ref output,
                                    output_bytes,
                                    ..
                                } = item
                            {
                                view.total_bytes = view
                                    .total_bytes
                                    .saturating_sub(entry.bytes)
                                    .saturating_add(output_bytes);
                                entry.path = output.clone();
                                entry.bytes = output_bytes;
                            }
                            view.stats.record(&item);
                            entry.result = Some(item);
                            view.processed_count += 1;
                        }
                    }
                    view.message = if view.cancelling {
                        format!(
                            "正在取消… 已处理 {} / {}",
                            view.processed_count, view.total_to_process
                        )
                    } else {
                        format!(
                            "正在处理 {} / {}…",
                            view.processed_count, view.total_to_process
                        )
                    };
                    cx.notify();
                });
                if updated.is_err() {
                    cancel.store(true, Ordering::Relaxed);
                    return;
                }
            }
            let _ = view.update(cx, |view, cx| {
                let was_cancelled = cancel.load(Ordering::Relaxed);
                let completed = view.processed_count;
                let total = view.total_to_process;
                view.busy = false;
                view.cancel = None;
                view.cancelling = false;
                view.processed_count = 0;
                view.total_to_process = 0;
                view.refresh_summary();
                view.refresh_destination_exists(cx);
                view.message = if was_cancelled && completed < total {
                    format!("已取消 · 已完成 {completed} / {total} 张")
                } else {
                    String::new()
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_batch(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
            self.cancelling = true;
            self.message = format!(
                "正在取消… 已处理 {} / {}",
                self.processed_count, self.total_to_process
            );
            cx.notify();
        }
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
