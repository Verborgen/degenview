//! Settings ▸ 账号同步: sign-in for the private sync server on the Oracle VPS.

use crate::host::sync::{SyncAction, SyncHost, SyncView};
use crate::service::vps_sync;
use crate::sync::engine::core::Phase;
use eframe::egui;
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct Form {
    started: bool,
    checking_status: bool,
    setup_required: Option<bool>,
    status_error: Option<String>,
    username: String,
    password: String,
    setup_code: String,
    busy: bool,
    error: Option<String>,
    notice: Option<String>,
}

static FORM: OnceLock<Mutex<Form>> = OnceLock::new();

fn form() -> &'static Mutex<Form> {
    FORM.get_or_init(|| Mutex::new(Form::default()))
}

pub fn panel(ui: &mut egui::Ui, sync: &SyncHost, view: &SyncView, _now_ms: i64) -> bool {
    if !vps_sync::is_logged_in() {
        login_panel(ui);
        return view.enabled;
    }
    account_panel(ui, sync, view);
    view.enabled
}

fn login_panel(ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    {
        let mut state = form().lock().unwrap();
        if !state.started {
            state.started = true;
            state.checking_status = true;
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let result = vps_sync::setup_required();
                if let Ok(mut state) = form().lock() {
                    state.checking_status = false;
                    match result {
                        Ok(required) => {
                            state.setup_required = Some(required);
                            state.status_error = None;
                        }
                        Err(error) => state.status_error = Some(error),
                    }
                }
                ctx.request_repaint();
            });
        }
    }

    ui.label(egui::RichText::new("账号同步").strong().size(15.0));
    ui.add_space(4.0);
    ui.label("登录后会自动同步自选股、指标公式、画图、布局和设置。");

    let status_error = {
        let state = form().lock().unwrap();
        state.status_error.clone()
    };
    if let Some(error) = status_error {
        ui.colored_label(egui::Color32::from_rgb(220, 120, 60), format!("无法连接同步服务器：{error}"));
        if ui.button("重试连接").clicked() {
            let ctx = ctx.clone();
            if let Ok(mut state) = form().lock() {
                state.checking_status = true;
                state.status_error = None;
                std::thread::spawn(move || {
                    let result = vps_sync::setup_required();
                    if let Ok(mut state) = form().lock() {
                        state.checking_status = false;
                        match result {
                            Ok(required) => state.setup_required = Some(required),
                            Err(error) => state.status_error = Some(error),
                        }
                    }
                    ctx.request_repaint();
                });
            }
        }
        ui.add_space(6.0);
    }

    let mut action: Option<bool> = None;
    {
        let mut state = form().lock().unwrap();
        if state.setup_required == Some(true) {
            ui.label("首次使用：请填写服务器初始化码");
            ui.add(
                egui::TextEdit::singleline(&mut state.setup_code)
                    .hint_text("初始化码")
                    .desired_width(260.0),
            );
        }
        ui.add(
            egui::TextEdit::singleline(&mut state.username)
                .hint_text("用户名")
                .desired_width(260.0),
        );
        ui.add(
            egui::TextEdit::singleline(&mut state.password)
                .hint_text("密码（至少 8 位）")
                .password(true)
                .desired_width(260.0),
        );

        let register_mode = state.setup_required == Some(true);
        let label = if register_mode { "注册并登录" } else { "登录" };
        let enabled = !state.busy && !state.username.trim().is_empty() && !state.password.is_empty();
        if ui.add_enabled(enabled, egui::Button::new(if state.busy { "连接中…" } else { label })).clicked() {
            action = Some(register_mode);
        }
        if state.checking_status {
            ui.small("正在检查服务器…");
        } else if state.setup_required.is_none() && state.status_error.is_none() {
            ui.small("无法获取初始化状态，可直接尝试登录。");
        }
        if let Some(error) = &state.error {
            ui.colored_label(egui::Color32::from_rgb(220, 90, 90), error);
        } else if let Some(notice) = &state.notice {
            ui.colored_label(egui::Color32::from_rgb(80, 180, 100), notice);
        }
        if let Some(register) = action {
            state.busy = true;
            state.error = None;
            state.notice = None;
            let username = state.username.trim().to_owned();
            let password = state.password.clone();
            let setup_code = state.setup_code.trim().to_owned();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let result = if register {
                    vps_sync::register(&username, &password, &setup_code)
                } else {
                    vps_sync::login(&username, &password)
                };
                if let Ok(mut state) = form().lock() {
                    state.busy = false;
                    match result {
                        Ok(info) => {
                            state.password.clear();
                            state.setup_code.clear();
                            state.notice = Some(format!("已登录：{}", info.username));
                            state.error = None;
                        }
                        Err(error) => state.error = Some(error),
                    }
                }
                ctx.request_repaint();
            });
        }
    }
    ui.add_space(8.0);
    ui.small(format!("同步服务器：{}", vps_sync::BASE_URL));
}

fn account_panel(ui: &mut egui::Ui, sync: &SyncHost, view: &SyncView) {
    ui.label(egui::RichText::new("账号同步").strong().size(15.0));
    ui.add_space(4.0);
    let username = vps_sync::username().unwrap_or_else(|| "已登录".into());
    ui.label(format!("当前账号：{username}"));
    let (phase_text, color) = match view.phase {
        Phase::Off => ("同步未开启".to_owned(), egui::Color32::GRAY),
        Phase::CheckingAccount => ("正在检查账号…".to_owned(), egui::Color32::GRAY),
        Phase::NeedsSetup => ("正在绑定账号…".to_owned(), egui::Color32::GRAY),
        Phase::AwaitingJoin => ("正在合并本机与云端数据…".to_owned(), egui::Color32::GRAY),
        Phase::Ready => ("已连接".to_owned(), egui::Color32::GRAY),
        Phase::Syncing => ("正在同步…".to_owned(), egui::Color32::from_rgb(80, 160, 230)),
        Phase::UpToDate => ("已同步".to_owned(), egui::Color32::from_rgb(70, 180, 100)),
        Phase::WaitingForNetwork => ("网络不可用，稍后自动重试".to_owned(), egui::Color32::from_rgb(220, 150, 60)),
        Phase::WaitingForAccount => ("登录已失效，请退出后重新登录".to_owned(), egui::Color32::from_rgb(220, 90, 90)),
        Phase::Paused(_) => ("同步已暂停".to_owned(), egui::Color32::from_rgb(220, 150, 60)),
        Phase::NeedsAttention => ("需要处理同步问题".to_owned(), egui::Color32::from_rgb(220, 150, 60)),
        Phase::Error(_) => ("同步出错".to_owned(), egui::Color32::from_rgb(220, 90, 90)),
    };
    ui.colored_label(color, phase_text);
    if view.pending > 0 {
        ui.small(format!("等待上传 {} 项", view.pending));
    }
    if let Some(error) = &view.last_error {
        ui.colored_label(egui::Color32::from_rgb(220, 90, 90), error);
    }

    let kline = vps_sync::kline::status();
    ui.add_space(4.0);
    ui.label(format!("K 线同步：{}", kline.message));
    if kline.running {
        ui.small("正在后台处理，完成后会自动导入本地 K 线档案。");
    }

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if ui.button("立即同步").clicked() {
            if view.enabled {
                sync.act(SyncAction::SyncNow);
            } else {
                sync.act(SyncAction::Enable);
            }
        }
        if ui.button("退出登录").clicked() {
            sync.act(SyncAction::Disable);
            vps_sync::logout();
            sync.vps_login_changed();
            if let Ok(mut state) = form().lock() {
                state.notice = None;
                state.error = None;
                state.setup_required = Some(false);
            }
        }
    });
    ui.add_space(6.0);
    ui.small("自选股、指标公式、画图、图表布局和设置会自动上传并合并；K 线文件由本机东财 swc8 目录上传，其他电脑自动下载并导入。");
    ui.small(format!("同步服务器：{}", vps_sync::BASE_URL));
}