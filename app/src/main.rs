use pclr_auth::{
    Account, AccountKind, AccountStore, poll_and_complete_microsoft_login,
    refresh_microsoft_account, request_microsoft_device_code,
};
use pclr_compat_pcl::{scan_minecraft_dir, set_version_star};
use pclr_core::{JavaRuntime, LoaderKind, PclrConfig, VersionInfo};
use pclr_download::{Downloader, MirrorMode};
use pclr_minecraft::launcher::{
    LaunchOptions, ensure_version_assets, launch_minecraft, resolve_version_launch_spec,
};
use pclr_minecraft::loaders::{
    AvailableLoaders, LoaderSelection, fetch_available_loaders, install_version_with_loader,
    try_repair_missing_optifine,
};
use pclr_minecraft::{ManifestVersion, fetch_version_manifest};
use pclr_resources::{ResourceKind, download_modrinth_project, search_modrinth};
use pclr_platform::{
    active_renderer_label, copy_to_clipboard, current_process_memory, detect_java_runtimes,
    ensure_portable_dirs, open_in_file_manager, open_url, resolve_portable_paths, select_best_java,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, VecModel};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    let process_start = Instant::now();
    let bench_mode = std::env::args().any(|arg| arg == "--bench-startup");

    // Default to ultra-light software renderer (~8.5ms startup / ~28MB RAM) unless overridden.
    if std::env::var_os("SLINT_BACKEND").is_none() {
        // SAFETY: called on the main thread before any worker threads are spawned.
        unsafe {
            std::env::set_var("SLINT_BACKEND", "winit-software");
        }
    }

    // Strict Zero-C-Drive Portable Root (always beside `PCLR.exe`, or `PCLR_HOME`)
    let portable_paths = resolve_portable_paths();
    let _ = ensure_portable_dirs(&portable_paths);

    // Load persistent config (`PCLR\config.toml`) & encrypted accounts (`PCLR\accounts.dat`)
    let config = Rc::new(RefCell::new(PclrConfig::load(&portable_paths.config_file)));
    let account_store = Rc::new(RefCell::new(AccountStore::load(
        &portable_paths.accounts_file,
    )));
    let config_path = portable_paths.config_file.clone();
    let accounts_path = portable_paths.accounts_file.clone();

    let ui = MainWindow::new()?;
    {
        let cfg = config.borrow();
        ui.invoke_apply_theme(cfg.dark_mode, cfg.seed_index);
        ui.set_dl_use_bmcl(cfg.use_bmclapi);
        ui.set_max_memory_mb(cfg.max_memory_mb as i32);
    }

    ui.set_portable_root_path(portable_paths.app_root.to_string_lossy().as_ref().into());
    ui.set_portable_data_path(portable_paths.data_dir.to_string_lossy().as_ref().into());
    ui.set_portable_cache_path(portable_paths.cache_dir.to_string_lossy().as_ref().into());
    ui.set_portable_runtime_path(portable_paths.runtime_dir.to_string_lossy().as_ref().into());
    ui.set_game_dir_path(
        portable_paths
            .default_game_dir
            .to_string_lossy()
            .as_ref()
            .into(),
    );
    ui.set_renderer_text(active_renderer_label().into());

    let current_game_dir: Rc<RefCell<PathBuf>> =
        Rc::new(RefCell::new(portable_paths.default_game_dir.clone()));
    let versions_state: Rc<RefCell<Vec<VersionInfo>>> = Rc::new(RefCell::new(Vec::new()));
    let java_runtimes_state: Rc<RefCell<Vec<JavaRuntime>>> = Rc::new(RefCell::new(Vec::new()));
    let is_demo_state: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    let cold_start_ms_holder: Rc<RefCell<f64>> = Rc::new(RefCell::new(0.0));
    let remote_manifest_versions: Rc<RefCell<Vec<ManifestVersion>>> =
        Rc::new(RefCell::new(Vec::new()));
    let available_loaders_state: Rc<RefCell<AvailableLoaders>> =
        Rc::new(RefCell::new(AvailableLoaders::default()));
    let mirror_mode: Rc<RefCell<MirrorMode>> = Rc::new(RefCell::new(if config.borrow().use_bmclapi {
        MirrorMode::BmclApi
    } else {
        MirrorMode::Official
    }));
    let live_log_buffer: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::with_capacity(120)));

    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("Failed to start async runtime"),
    );
    let downloader = Arc::new(Downloader::new().expect("Failed to init HTTP downloader"));

    // Sync active account to UI
    let sync_accounts_ui = {
        let ui_weak = ui.as_weak();
        let account_store = account_store.clone();
        let config = config.clone();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let store = account_store.borrow();
            let selected_id = config.borrow().selected_account_id.clone();
            let active = selected_id
                .as_deref()
                .and_then(|id| store.accounts.iter().find(|a| a.id == id))
                .or_else(|| store.accounts.first())
                .cloned()
                .unwrap_or_else(|| Account::new_offline("Steve"));

            ui.set_active_account_name(active.username.clone().into());
            ui.set_active_account_status(active.kind.label().into());
            ui.set_active_account_avatar(active.avatar_letter().into());

            let items: Vec<UiAccountItem> = store
                .accounts
                .iter()
                .map(|a| UiAccountItem {
                    id: a.id.clone().into(),
                    username: a.username.clone().into(),
                    kind_label: a.kind.label().into(),
                    avatar_letter: a.avatar_letter().into(),
                    active: a.id == active.id,
                })
                .collect();
            ui.set_accounts(ModelRc::new(VecModel::from(items)));
        }
    };
    sync_accounts_ui();

    // Helper: rank versions by pinned Hero + launch frequency (user's 1+6 spec) and refresh UI
    let refresh_versions_ui = {
        let ui_weak = ui.as_weak();
        let versions_state = versions_state.clone();
        let config = config.clone();
        move |keep_selected_name: Option<String>| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cfg = config.borrow();
            let mut list = versions_state.borrow_mut();

            // Sort: 1. Pinned hero (if any) -> 2. Launch count desc -> 3. Starred -> 4. Name asc
            list.sort_by(|a, b| {
                let a_pin = cfg.pinned_hero_version.as_deref() == Some(a.name.as_str());
                let b_pin = cfg.pinned_hero_version.as_deref() == Some(b.name.as_str());
                b_pin
                    .cmp(&a_pin)
                    .then_with(|| cfg.launch_count(&b.name).cmp(&cfg.launch_count(&a.name)))
                    .then_with(|| b.starred.cmp(&a.starred))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });

            let selected_idx = keep_selected_name
                .and_then(|name| list.iter().position(|v| v.name == name))
                .unwrap_or(0) as i32;

            apply_versions_to_ui(&ui, &list, &cfg, selected_idx);
        }
    };

    let refresh_memory = {
        let ui_weak = ui.as_weak();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mem = current_process_memory();
                ui.set_working_set_text(format!("{:.1} MB", mem.working_set_mb).into());
                ui.set_private_bytes_text(format!("{:.1} MB", mem.private_bytes_mb).into());
            }
        }
    };
    refresh_memory();

    ui.on_refresh_metrics({
        let refresh_memory = refresh_memory.clone();
        let ui_weak = ui.as_weak();
        move || {
            refresh_memory();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_toast_message("已刷新实时内存指标".into());
            }
        }
    });

    ui.on_theme_updated({
        let config = config.clone();
        let config_path = config_path.clone();
        move |dark, seed| {
            let mut cfg = config.borrow_mut();
            cfg.dark_mode = dark;
            cfg.seed_index = seed;
            let _ = cfg.save(&config_path);
        }
    });

    ui.on_set_max_memory({
        let config = config.clone();
        let config_path = config_path.clone();
        let ui_weak = ui.as_weak();
        move |mb| {
            {
                let mut cfg = config.borrow_mut();
                cfg.max_memory_mb = mb.max(512) as u32;
                let _ = cfg.save(&config_path);
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_toast_message(format!("最大游戏内存已设为 {mb} MB").into());
            }
        }
    });

    // Async scan helper (never blocks UI thread)
    let perform_scan = {
        let ui_weak = ui.as_weak();
        let versions_state = versions_state.clone();
        let is_demo_state = is_demo_state.clone();
        let current_game_dir = current_game_dir.clone();
        let refresh_versions_ui = refresh_versions_ui.clone();
        move |dir: PathBuf| {
            *current_game_dir.borrow_mut() = dir.clone();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_scan_summary_text("正在异步扫描游戏目录...".into());
            }
            let ui_weak_cb = ui_weak.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let report = scan_minecraft_dir(&dir);
                let _ = tx.send(report);
            });

            let versions_state = versions_state.clone();
            let is_demo_state = is_demo_state.clone();
            let refresh_versions_ui = refresh_versions_ui.clone();
            let timer = Timer::default();
            let timer_rc = Rc::new(RefCell::new(Some(timer)));
            let timer_clone = timer_rc.clone();
            if let Some(t) = timer_rc.borrow().as_ref() {
                t.start(slint::TimerMode::Repeated, Duration::from_millis(25), move || {
                    if let Ok(report) = rx.try_recv() {
                        if let Some(t) = timer_clone.borrow_mut().take() {
                            t.stop();
                        }
                        if let Some(ui) = ui_weak_cb.upgrade() {
                            let (display_versions, demo) = if report.versions.is_empty() {
                                (demo_versions(&report.game_dir), true)
                            } else {
                                (report.versions, false)
                            };

                            let summary = if demo {
                                format!(
                                    "便携目录 .minecraft 尚未安装版本（耗时 {:.1}ms），展示 1+6 示例矩阵",
                                    report.scan_elapsed_ms
                                )
                            } else {
                                format!(
                                    "已扫描 {} 个本地版本（耗时 {:.1}ms）· PCL2 隔离与 Setup.ini 兼容生效",
                                    display_versions.len(),
                                    report.scan_elapsed_ms
                                )
                            };

                            *versions_state.borrow_mut() = display_versions;
                            *is_demo_state.borrow_mut() = demo;
                            ui.set_is_demo_data(demo);
                            ui.set_scan_summary_text(summary.into());
                            refresh_versions_ui(None);
                        }
                    }
                });
            }
        }
    };

    // Initial async scans: strictly portable `.minecraft` + read-only Java scan
    perform_scan(portable_paths.default_game_dir.clone());
    {
        let ui_weak = ui.as_weak();
        let runtime_dir = portable_paths.runtime_dir.clone();
        let java_runtimes_state = java_runtimes_state.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtimes = detect_java_runtimes(Some(&runtime_dir));
            let _ = tx.send(runtimes);
        });
        let timer = Timer::default();
        let timer_rc = Rc::new(RefCell::new(Some(timer)));
        let timer_clone = timer_rc.clone();
        if let Some(t) = timer_rc.borrow().as_ref() {
            t.start(slint::TimerMode::Repeated, Duration::from_millis(30), move || {
                if let Ok(runtimes) = rx.try_recv() {
                    if let Some(t) = timer_clone.borrow_mut().take() {
                        t.stop();
                    }
                    *java_runtimes_state.borrow_mut() = runtimes.clone();
                    if let Some(ui) = ui_weak.upgrade() {
                        let count = runtimes.len();
                        ui.set_java_summary_text(
                            if count == 0 {
                                "未探测到 Java，后续可直接下载至 PCLR\\runtime".to_string()
                            } else {
                                format!("已探测到 {count} 个 Java 运行时（启动时按 MC 版本自动匹配）")
                            }
                            .into(),
                        );
                        let list: Vec<SharedString> = if runtimes.is_empty() {
                            vec!["暂无可用 Java".into()]
                        } else {
                            runtimes
                                .into_iter()
                                .map(|j| {
                                    let ver_tag = if j.major_version > 0 {
                                        format!("Java {}", j.major_version)
                                    } else {
                                        "Java".to_string()
                                    };
                                    format!("[{ver_tag}] {} ({})", j.label, j.path.display()).into()
                                })
                                .collect()
                        };
                        ui.set_java_list(ModelRc::new(VecModel::from(list)));
                    }
                }
            });
        }
    }

    ui.on_scan_game_dir({
        let perform_scan = perform_scan.clone();
        move |path_str| {
            let dir = PathBuf::from(path_str.as_str().trim());
            perform_scan(dir);
        }
    });

    ui.on_reset_to_portable_dir({
        let ui_weak = ui.as_weak();
        let perform_scan = perform_scan.clone();
        let portable_game_dir = portable_paths.default_game_dir.clone();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_game_dir_path(portable_game_dir.to_string_lossy().as_ref().into());
                ui.set_toast_message("已切回便携默认 .minecraft".into());
            }
            perform_scan(portable_game_dir.clone());
        }
    });

    ui.on_select_version({
        let ui_weak = ui.as_weak();
        let versions_state = versions_state.clone();
        move |idx| {
            if let Some(ui) = ui_weak.upgrade() {
                let list = versions_state.borrow();
                if let Some(ver) = list.get(idx as usize) {
                    ui.set_selected_version_index(idx);
                    ui.set_selected_version_name(ver.name.clone().into());
                    ui.set_selected_version_meta(
                        format!(
                            "{} {} · {}",
                            ver.loader.as_str(),
                            ver.mc_version,
                            if ver.isolated { "版本隔离" } else { "共享目录" }
                        )
                        .into(),
                    );
                    ui.set_toast_message(format!("已选定启动版本：{}", ver.name).into());
                }
            }
        }
    });

    ui.on_pin_hero_version({
        let ui_weak = ui.as_weak();
        let versions_state = versions_state.clone();
        let config = config.clone();
        let config_path = config_path.clone();
        let refresh_versions_ui = refresh_versions_ui.clone();
        move |idx| {
            let target_name = {
                let list = versions_state.borrow();
                list.get(idx as usize).map(|v| v.name.clone())
            };
            let Some(name) = target_name else { return };
            let pinned_now = {
                let mut cfg = config.borrow_mut();
                if cfg.pinned_hero_version.as_deref() == Some(name.as_str()) {
                    cfg.pinned_hero_version = None;
                    let _ = cfg.save(&config_path);
                    false
                } else {
                    cfg.pinned_hero_version = Some(name.clone());
                    let _ = cfg.save(&config_path);
                    true
                }
            };
            refresh_versions_ui(Some(name.clone()));
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_toast_message(
                    if pinned_now {
                        format!("已将「{name}」固定为首页 320×320 大卡")
                    } else {
                        "已取消固定大卡，恢复按启动次数自动排序".to_string()
                    }
                    .into(),
                );
            }
        }
    });

    ui.on_toggle_star({
        let ui_weak = ui.as_weak();
        let versions_state = versions_state.clone();
        let is_demo_state = is_demo_state.clone();
        let refresh_versions_ui = refresh_versions_ui.clone();
        move |idx| {
            let (name, msg) = {
                let mut list = versions_state.borrow_mut();
                let Some(ver) = list.get_mut(idx as usize) else {
                    return;
                };
                ver.starred = !ver.starred;
                let starred = ver.starred;
                let name = ver.name.clone();
                let dir = ver.dir.clone();

                let msg = if *is_demo_state.borrow() {
                    format!("演示模式：已切换「{name}」星标")
                } else {
                    match set_version_star(&dir, starred) {
                        Ok(()) => format!("已无损回写 {}\\PCL\\Setup.ini", name),
                        Err(e) => format!("回写 Setup.ini 失败: {e}"),
                    }
                };
                (name, msg)
            };

            refresh_versions_ui(Some(name));
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_toast_message(msg.into());
            }
        }
    });

    let open_or_create_dir = {
        let ui_weak = ui.as_weak();
        move |path: PathBuf, label: &str, auto_create: bool| {
            if auto_create && !path.exists() {
                let _ = std::fs::create_dir_all(&path);
            }
            let msg = if !path.exists() {
                format!("{label} 尚未创建：{}", path.display())
            } else {
                match open_in_file_manager(&path) {
                    Ok(()) => format!("已打开{label}"),
                    Err(e) => format!("打开{label}失败：{e}"),
                }
            };
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_toast_message(msg.into());
            }
        }
    };

    ui.on_open_dir({
        let open_or_create_dir = open_or_create_dir.clone();
        move |path_str| {
            open_or_create_dir(PathBuf::from(path_str.as_str()), "目录", false);
        }
    });

    let active_instance_root = {
        let ui_weak = ui.as_weak();
        let versions_state = versions_state.clone();
        let current_game_dir = current_game_dir.clone();
        let is_demo_state = is_demo_state.clone();
        move || -> PathBuf {
            let base = current_game_dir.borrow().clone();
            if *is_demo_state.borrow() {
                return base;
            }
            if let Some(ui) = ui_weak.upgrade() {
                let idx = ui.get_selected_version_index() as usize;
                if let Some(ver) = versions_state.borrow().get(idx)
                    && ver.isolated
                {
                    return ver.dir.clone();
                }
            }
            base
        }
    };

    ui.on_open_game_dir({
        let active_instance_root = active_instance_root.clone();
        let open_or_create_dir = open_or_create_dir.clone();
        move || open_or_create_dir(active_instance_root(), "游戏目录", true)
    });

    ui.on_open_mods_dir({
        let active_instance_root = active_instance_root.clone();
        let open_or_create_dir = open_or_create_dir.clone();
        move || open_or_create_dir(active_instance_root().join("mods"), "模组目录", true)
    });

    ui.on_open_shaders_dir({
        let active_instance_root = active_instance_root.clone();
        let open_or_create_dir = open_or_create_dir.clone();
        move || open_or_create_dir(active_instance_root().join("shaderpacks"), "光影目录", true)
    });

    // ==================== Phase 1B: Account Modal & Auth Callbacks ====================
    ui.on_account_clicked({
        let ui_weak = ui.as_weak();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_account_modal_open(true);
            }
        }
    });

    ui.on_select_account({
        let config = config.clone();
        let config_path = config_path.clone();
        let sync_accounts_ui = sync_accounts_ui.clone();
        let ui_weak = ui.as_weak();
        move |acc_id| {
            {
                let mut cfg = config.borrow_mut();
                cfg.selected_account_id = Some(acc_id.to_string());
                let _ = cfg.save(&config_path);
            }
            sync_accounts_ui();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_account_modal_open(false);
                ui.set_toast_message(format!("已切换账号：{}", ui.get_active_account_name()).into());
            }
        }
    });

    ui.on_add_offline_account({
        let account_store = account_store.clone();
        let accounts_path = accounts_path.clone();
        let config = config.clone();
        let config_path = config_path.clone();
        let sync_accounts_ui = sync_accounts_ui.clone();
        let ui_weak = ui.as_weak();
        move |name| {
            let trimmed = name.as_str().trim();
            if trimmed.is_empty() {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_toast_message("请输入离线玩家名".into());
                }
                return;
            }
            let acc = Account::new_offline(trimmed);
            let acc_id = acc.id.clone();
            let username = acc.username.clone();
            {
                let mut store = account_store.borrow_mut();
                store.upsert(acc);
                let _ = store.save(&accounts_path);
            }
            {
                let mut cfg = config.borrow_mut();
                cfg.selected_account_id = Some(acc_id);
                let _ = cfg.save(&config_path);
            }
            sync_accounts_ui();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_offline_name_input("".into());
                ui.set_account_modal_open(false);
                ui.set_toast_message(format!("已添加并启用离线账号：{username}").into());
            }
        }
    });

    ui.on_copy_ms_code({
        let ui_weak = ui.as_weak();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                let code = ui.get_ms_user_code();
                if !code.is_empty() {
                    let _ = copy_to_clipboard(code.as_str());
                    ui.set_toast_message(format!("已复制授权码：{code}").into());
                }
            }
        }
    });

    ui.on_start_ms_login({
        let ui_weak = ui.as_weak();
        let runtime = runtime.clone();
        let config = config.clone();
        let config_path = config_path.clone();
        let account_store = account_store.clone();
        let accounts_path = accounts_path.clone();
        let sync_accounts_ui = sync_accounts_ui.clone();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_ms_login_pending(true);
                ui.set_ms_user_code("".into());
                ui.set_ms_device_code_hint("正在连接微软登录服务，即将自动打开浏览器...".into());
            }

            let ui_weak_prompt = ui_weak.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            runtime.spawn(async move {
                match request_microsoft_device_code().await {
                    Ok(prompt) => {
                        let code = prompt.user_code.clone();
                        let uri = prompt.verification_uri.clone();
                        let prefilled_url = format!("{uri}?otc={code}");
                        let _ = copy_to_clipboard(&code);
                        let _ = open_url(&prefilled_url);
                        let ui_w = ui_weak_prompt.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                ui.set_ms_user_code(code.into());
                                ui.set_ms_device_code_hint(
                                    format!("已在浏览器打开微软登录页（{uri}），完成确认后这里将自动登录！")
                                        .into(),
                                );
                            }
                        });
                        let res = poll_and_complete_microsoft_login(&prompt).await;
                        let _ = tx.send(res);
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                    }
                }
            });

            let ui_weak_done = ui_weak.clone();
            let account_store = account_store.clone();
            let accounts_path = accounts_path.clone();
            let config = config.clone();
            let config_path = config_path.clone();
            let sync_accounts_ui = sync_accounts_ui.clone();
            let timer = Timer::default();
            let timer_rc = Rc::new(RefCell::new(Some(timer)));
            let timer_clone = timer_rc.clone();
            if let Some(t) = timer_rc.borrow().as_ref() {
                t.start(slint::TimerMode::Repeated, Duration::from_millis(120), move || {
                    if let Ok(result) = rx.try_recv() {
                        if let Some(t) = timer_clone.borrow_mut().take() {
                            t.stop();
                        }
                        if let Some(ui) = ui_weak_done.upgrade() {
                            ui.set_ms_login_pending(false);
                            match result {
                                Ok(account) => {
                                    let name = account.username.clone();
                                    let id = account.id.clone();
                                    {
                                        let mut store = account_store.borrow_mut();
                                        store.upsert(account);
                                        let _ = store.save(&accounts_path);
                                    }
                                    {
                                        let mut cfg = config.borrow_mut();
                                        cfg.selected_account_id = Some(id);
                                        let _ = cfg.save(&config_path);
                                    }
                                    sync_accounts_ui();
                                    ui.set_ms_user_code("".into());
                                    ui.set_ms_device_code_hint("".into());
                                    ui.set_account_modal_open(false);
                                    ui.set_toast_message(format!("微软正版登录成功：{name}").into());
                                }
                                Err(e) => {
                                    ui.set_ms_device_code_hint(format!("登录失败：{e}").into());
                                }
                            }
                        }
                    }
                });
            }
        }
    });

    ui.on_copy_game_log({
        let ui_weak = ui.as_weak();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                let text = ui.get_game_log_tail();
                let _ = copy_to_clipboard(text.as_str());
                ui.set_toast_message("已复制完整运行日志到剪贴板".into());
            }
        }
    });

    // ==================== Phase 1B: Real Minecraft Launch ====================
    ui.on_launch_clicked({
        let ui_weak = ui.as_weak();
        let versions_state = versions_state.clone();
        let java_runtimes_state = java_runtimes_state.clone();
        let current_game_dir = current_game_dir.clone();
        let is_demo_state = is_demo_state.clone();
        let account_store = account_store.clone();
        let accounts_path = accounts_path.clone();
        let config = config.clone();
        let config_path = config_path.clone();
        let refresh_versions_ui = refresh_versions_ui.clone();
        let runtime = runtime.clone();
        let downloader = downloader.clone();
        let mirror_mode = mirror_mode.clone();
        let dl_temp_dir = portable_paths.downloads_temp_dir.clone();
        let tmp_dir = portable_paths.tmp_dir.clone();
        let log_file = portable_paths.logs_dir.join("latest-game.log");
        let live_log_buffer = live_log_buffer.clone();

        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if ui.get_game_running() {
                ui.set_log_modal_open(true);
                return;
            }
            if *is_demo_state.borrow() {
                ui.set_toast_message("当前展示为示例卡片，请先到「下载」安装或放入真实版本到 .minecraft\\versions".into());
                return;
            }
            let idx = ui.get_selected_version_index() as usize;
            let Some(ver) = versions_state.borrow().get(idx).cloned() else {
                ui.set_toast_message("请先选择一个要启动的版本".into());
                return;
            };

            let game_dir = current_game_dir.borrow().clone();
            let mode = *mirror_mode.borrow();
            let resolved = match resolve_version_launch_spec(&game_dir, &ver.name, mode) {
                Ok(r) => r,
                Err(e) => {
                    ui.set_game_log_tail(format!("[PCLR][ERR] 解析版本配置失败：{e}").into());
                    ui.set_log_modal_open(true);
                    ui.set_toast_message(format!("解析版本配置失败：{e}").into());
                    return;
                }
            };

            let runtimes = java_runtimes_state.borrow().clone();
            let Some(java) = select_best_java(&runtimes, resolved.required_java_major).cloned()
            else {
                ui.set_toast_message(
                    format!(
                        "未找到可用 Java（该版本推荐 Java {}），请安装 Java 或放入 PCLR\\runtime",
                        resolved.required_java_major
                    )
                    .into(),
                );
                return;
            };

            // Pick active account
            let active_account = {
                let store = account_store.borrow();
                let selected_id = config.borrow().selected_account_id.clone();
                selected_id
                    .as_deref()
                    .and_then(|id| store.accounts.iter().find(|a| a.id == id))
                    .or_else(|| store.accounts.first())
                    .cloned()
                    .unwrap_or_else(|| Account::new_offline("Steve"))
            };

            let max_memory_mb = {
                let mut cfg = config.borrow_mut();
                cfg.record_launch(&ver.name);
                let _ = cfg.save(&config_path);
                cfg.max_memory_mb
            };
            refresh_versions_ui(Some(ver.name.clone()));

            let init_header = format!(
                "[PCLR] 准备启动: {} | Java {} ({}) | 内存: {}M | 隔离: {} | 待补全依赖: {}",
                ver.name,
                java.major_version,
                java.path.display(),
                max_memory_mb,
                ver.isolated,
                resolved.missing_downloads.len()
            );
            if let Ok(mut buf) = live_log_buffer.lock() {
                buf.clear();
                buf.push_back(init_header.clone());
            }
            ui.set_game_log_tail(init_header.into());
            ui.set_game_running(true);
            ui.set_toast_message(
                if !resolved.missing_downloads.is_empty() {
                    format!(
                        "正在自动补全 {} 个缺失依赖库后启动「{}」...",
                        resolved.missing_downloads.len(),
                        ver.name
                    )
                } else {
                    format!(
                        "正在使用 Java {} 启动「{}」...",
                        if java.major_version > 0 {
                            java.major_version.to_string()
                        } else {
                            "?".to_string()
                        },
                        ver.name
                    )
                }
                .into(),
            );

            let ui_weak_run = ui_weak.clone();
            let log_buf = live_log_buffer.clone();
            let dl = downloader.clone();
            let dl_temp_dir = dl_temp_dir.clone();
            let tmp_dir = tmp_dir.clone();
            let log_file = log_file.clone();
            let accounts_path = accounts_path.clone();
            let ver_name = ver.name.clone();
            let isolated = ver.isolated;

            runtime.spawn(async move {
                // 1. Refresh MS token silently if needed
                let account = if active_account.kind == AccountKind::Microsoft {
                    match refresh_microsoft_account(&active_account).await {
                        Ok(refreshed) => {
                            let mut store = AccountStore::load(&accounts_path);
                            store.upsert(refreshed.clone());
                            let _ = store.save(&accounts_path);
                            refreshed
                        }
                        Err(e) => {
                            let ui_w = ui_weak_run.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    ui.set_game_running(false);
                                    ui.set_toast_message(format!("微软令牌刷新失败：{e}").into());
                                }
                            });
                            return;
                        }
                    }
                } else {
                    active_account
                };

                // 2. PCL2-style pre-launch auto-repair (libraries + OptiFine auto-patcher)
                let mut launch_spec = resolved;
                if !launch_spec.missing_downloads.is_empty()
                    || !launch_spec.missing_unresolved.is_empty()
                {
                    // 2a. Auto-repair missing OptiFine + launchwrapper via BMCLAPI + optifine.Patcher
                    let mut all_missing_paths: Vec<PathBuf> = launch_spec
                        .missing_downloads
                        .iter()
                        .map(|t| t.dest.clone())
                        .chain(launch_spec.missing_unresolved.iter().cloned())
                        .collect();
                    let has_missing_optifine = all_missing_paths
                        .iter()
                        .any(|p| p.to_string_lossy().contains("OptiFine-"));
                    if has_missing_optifine {
                        let ui_w_of = ui_weak_run.clone();
                        match try_repair_missing_optifine(
                            &dl,
                            &game_dir,
                            &dl_temp_dir,
                            &tmp_dir,
                            &java.path,
                            &launch_spec.client_jar,
                            &all_missing_paths,
                            move |prog| {
                                let ui_w = ui_w_of.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = ui_w.upgrade() {
                                        ui.set_toast_message(
                                            format!("{}...", prog.stage).into(),
                                        );
                                    }
                                });
                            },
                        )
                        .await
                        {
                            Ok(true) => {
                                if let Ok(mut g) = log_buf.lock() {
                                    g.push_back(
                                        "[PCLR] 已从 BMCLAPI 自动下载并补丁修复 OptiFine 与 launchwrapper 库"
                                            .to_string(),
                                    );
                                }
                                if let Ok(refreshed) =
                                    resolve_version_launch_spec(&game_dir, &ver_name, mode)
                                {
                                    launch_spec = refreshed;
                                }
                            }
                            Ok(false) => {}
                            Err(e) => {
                                if let Ok(mut g) = log_buf.lock() {
                                    g.push_back(format!("[PCLR][WARN] OptiFine 自动修复失败: {e}"));
                                }
                            }
                        }
                        all_missing_paths.clear();
                    }

                    // 2b. Download remaining missing Mojang / Fabric / Forge libraries
                    if !launch_spec.missing_downloads.is_empty() {
                        let missing = std::mem::take(&mut launch_spec.missing_downloads);
                        let count = missing.len();
                        let ui_w_dl = ui_weak_run.clone();
                        let dl_res = dl
                            .download_batch(
                                format!("补全 {ver_name} 缺失依赖"),
                                missing,
                                &dl_temp_dir,
                                12,
                                move |prog| {
                                    let ui_w = ui_w_dl.clone();
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = ui_w.upgrade() {
                                            ui.set_toast_message(
                                                format!(
                                                    "正在补全依赖 ({}/{})...",
                                                    prog.completed_files, prog.total_files
                                                )
                                                .into(),
                                            );
                                        }
                                    });
                                },
                            )
                            .await;
                        if let Err(e) = dl_res {
                            let msg = format!("[PCLR][WARN] 部分依赖补全失败（共 {count} 项）：{e}");
                            if let Ok(mut g) = log_buf.lock() {
                                g.push_back(msg);
                                if e.to_string().to_ascii_lowercase().contains("optifine")
                                    || e.to_string().to_ascii_lowercase().contains("minecraftforge")
                                {
                                    g.push_back(
                                        "[PCLR][提示] 若部分旧版 Forge/OptiFine 补丁库缺失，也可将旧 PCL2 的 .minecraft\\libraries\\ 合并到 PCLR\\.minecraft\\libraries\\。"
                                            .to_string(),
                                    );
                                }
                            }
                        }
                        if let Ok(refreshed) =
                            resolve_version_launch_spec(&game_dir, &ver_name, mode)
                        {
                            launch_spec = refreshed;
                        }
                    }
                }

                // 2.5 PCL2-style pre-launch asset integrity check (fixes zh_cn.json, CJK unifont, sounds!)
                {
                    let ui_w_assets = ui_weak_run.clone();
                    match ensure_version_assets(
                        &dl,
                        mode,
                        &game_dir,
                        &dl_temp_dir,
                        &launch_spec,
                        move |prog| {
                            let ui_w = ui_w_assets.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    let speed_mb = prog.speed_bytes_per_sec / (1024.0 * 1024.0);
                                    ui.set_toast_message(
                                        format!(
                                            "正在补全中文与游戏资源 ({}/{}) · {:.1} MB/s...",
                                            prog.completed_files, prog.total_files, speed_mb
                                        )
                                        .into(),
                                    );
                                }
                            });
                        },
                    )
                    .await
                    {
                        Ok(repaired) if repaired > 0 => {
                            let msg = format!("[PCLR] 已自动补全 {repaired} 个缺失资源文件（含中文语言与字体）");
                            if let Ok(mut g) = log_buf.lock() {
                                g.push_back(msg);
                            }
                        }
                        Err(e) => {
                            let msg = format!("[PCLR][WARN] 资源文件补全不完整：{e}");
                            if let Ok(mut g) = log_buf.lock() {
                                g.push_back(msg);
                            }
                        }
                        _ => {}
                    }
                }

                // 3. Spawn Minecraft & drain all logs cleanly
                let opts = LaunchOptions {
                    game_dir,
                    version_name: ver_name.clone(),
                    isolated,
                    java_executable: java.path,
                    max_memory_mb,
                    player_name: account.username,
                    player_uuid: account.uuid,
                    access_token: account.access_token,
                    user_type: account.kind.mc_user_type().to_string(),
                    pclr_tmp_dir: tmp_dir,
                    log_file,
                };

                let ui_w_log = ui_weak_run.clone();
                let log_buf_cb = log_buf.clone();
                match launch_minecraft(&opts, &launch_spec, move |line| {
                    let snapshot = if let Ok(mut guard) = log_buf_cb.lock() {
                        if guard.len() >= 150 {
                            guard.pop_front();
                        }
                        guard.push_back(line);
                        guard.iter().cloned().collect::<Vec<_>>().join("\n")
                    } else {
                        return;
                    };
                    let ui_w = ui_w_log.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_w.upgrade() {
                            ui.set_game_log_tail(snapshot.into());
                        }
                    });
                }) {
                    Ok(running) => {
                        let status = tokio::task::spawn_blocking(move || running.wait()).await;
                        let code = status.ok().and_then(|r| r.ok()).and_then(|s| s.code());
                        let final_log = log_buf
                            .lock()
                            .map(|g| g.iter().cloned().collect::<Vec<_>>().join("\n"))
                            .unwrap_or_default();
                        let ui_w = ui_weak_run.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                ui.set_game_running(false);
                                if !final_log.is_empty() {
                                    ui.set_game_log_tail(final_log.into());
                                }
                                match code {
                                    Some(0) => ui.set_toast_message(
                                        format!("「{ver_name}」已正常退出").into(),
                                    ),
                                    Some(c) => {
                                        ui.set_toast_message(
                                            format!("「{ver_name}」异常退出 (code={c})，已打开日志")
                                                .into(),
                                        );
                                        ui.set_log_modal_open(true);
                                    }
                                    None => ui.set_toast_message(
                                        format!("「{ver_name}」进程已结束").into(),
                                    ),
                                }
                            }
                        });
                    }
                    Err(e) => {
                        let ui_w = ui_weak_run.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                ui.set_game_running(false);
                                ui.set_game_log_tail(format!("[PCLR][ERR] 启动失败：{e}").into());
                                ui.set_log_modal_open(true);
                                ui.set_toast_message(format!("启动失败：{e}").into());
                            }
                        });
                    }
                }
            });
        }
    });

    ui.on_notifications_clicked({
        let ui_weak = ui.as_weak();
        let refresh_memory = refresh_memory.clone();
        move || {
            refresh_memory();
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_game_running() {
                    ui.set_log_modal_open(true);
                } else {
                    let cold = ui.get_cold_start_text();
                    let ram = ui.get_working_set_text();
                    ui.set_toast_message(format!("零 C 盘便携模式 · 首帧 {cold} · 内存 {ram}").into());
                }
            }
        }
    });

    // ==================== Phase 1A: Download & Auto-Install Wiring ====================
    let apply_remote_filter = {
        let ui_weak = ui.as_weak();
        let remote_manifest_versions = remote_manifest_versions.clone();
        move |query: String, kind_filter: i32| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let q = query.trim().to_ascii_lowercase();
            let list = remote_manifest_versions.borrow();
            let filtered: Vec<UiRemoteVersion> = list
                .iter()
                .filter(|v| {
                    let kind_ok = match kind_filter {
                        0 => v.kind == "release",
                        1 => v.kind == "snapshot",
                        2 => v.kind == "old_beta" || v.kind == "old_alpha",
                        _ => true,
                    };
                    kind_ok && (q.is_empty() || v.id.to_ascii_lowercase().contains(&q))
                })
                .take(120)
                .map(|v| UiRemoteVersion {
                    id: v.id.clone().into(),
                    kind_label: v.kind_label().into(),
                    is_release: v.kind == "release",
                    release_date: v.release_date().into(),
                })
                .collect();
            ui.set_dl_versions(ModelRc::new(VecModel::from(filtered)));
        }
    };

    ui.on_dl_filter_changed({
        let apply_remote_filter = apply_remote_filter.clone();
        move |q, kind| apply_remote_filter(q.to_string(), kind)
    });

    ui.on_dl_toggle_mirror({
        let ui_weak = ui.as_weak();
        let mirror_mode = mirror_mode.clone();
        let config = config.clone();
        let config_path = config_path.clone();
        move || {
            let mut mode = mirror_mode.borrow_mut();
            *mode = match *mode {
                MirrorMode::BmclApi => MirrorMode::Official,
                MirrorMode::Official => MirrorMode::BmclApi,
            };
            let use_bmcl = *mode == MirrorMode::BmclApi;
            {
                let mut cfg = config.borrow_mut();
                cfg.use_bmclapi = use_bmcl;
                let _ = cfg.save(&config_path);
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_dl_use_bmcl(use_bmcl);
                ui.set_toast_message(
                    if use_bmcl {
                        "已切换下载源：BMCLAPI 国内加速（失败自动回退官方源）"
                    } else {
                        "已切换下载源：Mojang 官方源（失败自动回退 BMCLAPI）"
                    }
                    .into(),
                );
            }
        }
    });

    // Helper: fetch available Fabric / NeoForge / Forge / OptiFine for selected MC version
    let fetch_loaders_for_mc = {
        let ui_weak = ui.as_weak();
        let runtime = runtime.clone();
        let downloader = downloader.clone();
        let mirror_mode = mirror_mode.clone();
        let available_loaders_state = available_loaders_state.clone();
        move |mc_ver: String| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_dl_loader_kind(0);
                ui.set_dl_selected_loader_ver("".into());
                ui.set_dl_loader_versions(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
                ui.set_dl_fabric_count(0);
                ui.set_dl_neoforge_count(0);
                ui.set_dl_forge_count(0);
                ui.set_dl_optifine_count(0);
                ui.set_dl_loader_status(format!("正在查询 {mc_ver} 的 Fabric/NeoForge/Forge/OptiFine...").into());
            }
            let dl = downloader.clone();
            let mode = *mirror_mode.borrow();
            let mc_req = mc_ver.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            runtime.spawn(async move {
                let avail = fetch_available_loaders(&dl, mode, &mc_req).await;
                let _ = tx.send(avail);
            });

            let ui_weak_cb = ui_weak.clone();
            let available_loaders_state = available_loaders_state.clone();
            let timer = Timer::default();
            let timer_rc = Rc::new(RefCell::new(Some(timer)));
            let timer_clone = timer_rc.clone();
            if let Some(t) = timer_rc.borrow().as_ref() {
                t.start(slint::TimerMode::Repeated, Duration::from_millis(40), move || {
                    if let Ok(avail) = rx.try_recv() {
                        if let Some(t) = timer_clone.borrow_mut().take() {
                            t.stop();
                        }
                        if let Some(ui) = ui_weak_cb.upgrade()
                            && ui.get_dl_selected_id().as_str() == avail.mc_version
                        {
                            ui.set_dl_fabric_count(avail.fabric.len() as i32);
                            ui.set_dl_neoforge_count(avail.neoforge.len() as i32);
                            ui.set_dl_forge_count(avail.forge.len() as i32);
                            ui.set_dl_optifine_count(avail.optifine.len() as i32);
                            ui.set_dl_loader_status(
                                format!(
                                    "可用：Fabric {} · NeoForge {} · Forge {} · OptiFine {}",
                                    avail.fabric.len(),
                                    avail.neoforge.len(),
                                    avail.forge.len(),
                                    avail.optifine.len()
                                )
                                .into(),
                            );
                            *available_loaders_state.borrow_mut() = avail;
                        }
                    }
                });
            }
        }
    };

    ui.on_dl_select_remote({
        let ui_weak = ui.as_weak();
        let fetch_loaders_for_mc = fetch_loaders_for_mc.clone();
        move |ver_id| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_dl_selected_id(ver_id.clone());
                ui.set_dl_custom_name(ver_id.clone());
            }
            fetch_loaders_for_mc(ver_id.to_string());
        }
    });

    ui.on_dl_select_loader_kind({
        let ui_weak = ui.as_weak();
        let available_loaders_state = available_loaders_state.clone();
        move |kind| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mc = ui.get_dl_selected_id().to_string();
            let avail = available_loaders_state.borrow();
            ui.set_dl_loader_kind(kind);

            let versions: Vec<String> = match kind {
                1 => avail.fabric.iter().take(6).map(|e| e.version.clone()).collect(),
                2 => avail.neoforge.iter().take(6).map(|e| e.version.clone()).collect(),
                3 => avail.forge.iter().take(6).map(|e| e.version.clone()).collect(),
                4 => avail.optifine.iter().take(6).map(|e| e.display_version()).collect(),
                _ => Vec::new(),
            };

            let first = versions.first().cloned().unwrap_or_default();
            let suggested_name = match kind {
                1 if !first.is_empty() => format!("{mc}-Fabric {first}"),
                2 if !first.is_empty() => format!("{mc}-NeoForge {first}"),
                3 if !first.is_empty() => format!("{mc}-Forge {first}"),
                4 if !first.is_empty() => format!("{mc}-OptiFine_{first}"),
                _ => mc,
            };

            let model: Vec<SharedString> = versions.into_iter().map(Into::into).collect();
            ui.set_dl_loader_versions(ModelRc::new(VecModel::from(model)));
            ui.set_dl_selected_loader_ver(first.into());
            ui.set_dl_custom_name(suggested_name.into());
        }
    });

    ui.on_dl_select_loader_ver({
        let ui_weak = ui.as_weak();
        move |ver| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mc = ui.get_dl_selected_id().to_string();
            let kind = ui.get_dl_loader_kind();
            ui.set_dl_selected_loader_ver(ver.clone());
            let v = ver.as_str();
            let suggested = match kind {
                1 => format!("{mc}-Fabric {v}"),
                2 => format!("{mc}-NeoForge {v}"),
                3 => format!("{mc}-Forge {v}"),
                4 => format!("{mc}-OptiFine_{v}"),
                _ => mc,
            };
            ui.set_dl_custom_name(suggested.into());
        }
    });

    ui.on_dl_refresh_manifest({
        let ui_weak = ui.as_weak();
        let runtime = runtime.clone();
        let downloader = downloader.clone();
        let mirror_mode = mirror_mode.clone();
        let manifests_dir = portable_paths.manifests_cache_dir.clone();
        let remote_manifest_versions = remote_manifest_versions.clone();
        let apply_remote_filter = apply_remote_filter.clone();
        let fetch_loaders_for_mc = fetch_loaders_for_mc.clone();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_dl_manifest_status("正在拉取版本清单...".into());
            }
            let mode = *mirror_mode.borrow();
            let dl = downloader.clone();
            let cache_dir = manifests_dir.clone();
            let (tx, rx) = std::sync::mpsc::channel();

            runtime.spawn(async move {
                let res = fetch_version_manifest(&dl, mode, &cache_dir).await;
                let _ = tx.send(res);
            });

            let ui_weak_cb = ui_weak.clone();
            let remote_manifest_versions = remote_manifest_versions.clone();
            let apply_remote_filter = apply_remote_filter.clone();
            let fetch_loaders_for_mc = fetch_loaders_for_mc.clone();
            let timer = Timer::default();
            let timer_rc = Rc::new(RefCell::new(Some(timer)));
            let timer_clone = timer_rc.clone();
            if let Some(t) = timer_rc.borrow().as_ref() {
                t.start(slint::TimerMode::Repeated, Duration::from_millis(35), move || {
                    if let Ok(result) = rx.try_recv() {
                        if let Some(t) = timer_clone.borrow_mut().take() {
                            t.stop();
                        }
                        if let Some(ui) = ui_weak_cb.upgrade() {
                            match result {
                                Ok(manifest) => {
                                    let total = manifest.versions.len();
                                    let latest_rel = manifest.latest.release.clone();
                                    *remote_manifest_versions.borrow_mut() = manifest.versions;
                                    ui.set_dl_latest_release(latest_rel.clone().into());
                                    ui.set_dl_manifest_status(
                                        format!("已加载 {total} 个版本 · 最新正式版 {latest_rel}")
                                            .into(),
                                    );
                                    if ui.get_dl_selected_id().is_empty() {
                                        ui.set_dl_selected_id(latest_rel.clone().into());
                                        ui.set_dl_custom_name(latest_rel.clone().into());
                                        fetch_loaders_for_mc(latest_rel);
                                    }
                                    apply_remote_filter(
                                        ui.get_dl_search_query().to_string(),
                                        ui.get_dl_filter_kind(),
                                    );
                                }
                                Err(err) => {
                                    ui.set_dl_manifest_status(format!("拉取失败：{err}").into());
                                }
                            }
                        }
                    }
                });
            }
        }
    });

    ui.on_dl_start_install({
        let ui_weak = ui.as_weak();
        let runtime = runtime.clone();
        let downloader = downloader.clone();
        let mirror_mode = mirror_mode.clone();
        let remote_manifest_versions = remote_manifest_versions.clone();
        let available_loaders_state = available_loaders_state.clone();
        let java_runtimes_state = java_runtimes_state.clone();
        let current_game_dir = current_game_dir.clone();
        let temp_dir = portable_paths.downloads_temp_dir.clone();
        let pclr_tmp = portable_paths.tmp_dir.clone();
        let perform_scan = perform_scan.clone();
        move |ver_id, custom_name| {
            let entry = remote_manifest_versions
                .borrow()
                .iter()
                .find(|v| v.id == ver_id.as_str())
                .cloned();
            let Some(entry) = entry else {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_toast_message("未在清单中找到该版本，请先刷新列表".into());
                }
                return;
            };

            let (loader_kind, chosen_ver) = ui_weak
                .upgrade()
                .map(|u| (u.get_dl_loader_kind(), u.get_dl_selected_loader_ver().to_string()))
                .unwrap_or((0, String::new()));

            let loader_selection = {
                let avail = available_loaders_state.borrow();
                match loader_kind {
                    1 if !chosen_ver.is_empty() => LoaderSelection::Fabric {
                        loader_version: chosen_ver,
                    },
                    2 => avail
                        .neoforge
                        .iter()
                        .find(|e| e.version == chosen_ver)
                        .or_else(|| avail.neoforge.first())
                        .map(|e| LoaderSelection::NeoForge {
                            version: e.version.clone(),
                            installer_path: e.installer_path.clone(),
                        })
                        .unwrap_or(LoaderSelection::Vanilla),
                    3 if !chosen_ver.is_empty() => LoaderSelection::Forge {
                        version: chosen_ver,
                    },
                    4 => avail
                        .optifine
                        .iter()
                        .find(|e| e.display_version() == chosen_ver)
                        .or_else(|| avail.optifine.first())
                        .map(|e| LoaderSelection::OptiFine {
                            optifine_type: e.optifine_type.clone(),
                            patch: e.patch.clone(),
                        })
                        .unwrap_or(LoaderSelection::Vanilla),
                    _ => LoaderSelection::Vanilla,
                }
            };

            let java_exe = {
                let rts = java_runtimes_state.borrow();
                select_best_java(&rts, 21).map(|j| j.path.clone())
            };

            let game_dir = current_game_dir.borrow().clone();
            let mode = *mirror_mode.borrow();
            let dl = downloader.clone();
            let tmp = temp_dir.clone();
            let pclr_tmp = pclr_tmp.clone();
            let custom = custom_name.to_string();

            if let Some(ui) = ui_weak.upgrade() {
                ui.set_dl_installing(true);
                ui.set_dl_progress(0.0);
                ui.set_dl_stage_text(format!("准备安装 {custom}...").into());
                ui.set_dl_detail_text("连接镜像源中...".into());
            }

            let ui_weak_prog = ui_weak.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            runtime.spawn(async move {
                let ui_weak_inner = ui_weak_prog.clone();
                let res = install_version_with_loader(
                    &dl,
                    mode,
                    &game_dir,
                    &tmp,
                    &pclr_tmp,
                    java_exe.as_deref(),
                    &entry,
                    &custom,
                    &loader_selection,
                    move |prog| {
                        let ui_w = ui_weak_inner.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                let ratio = if prog.total_files == 0 {
                                    0.0
                                } else {
                                    prog.completed_files as f32 / prog.total_files as f32
                                };
                                let speed_mb = prog.speed_bytes_per_sec / (1024.0 * 1024.0);
                                ui.set_dl_progress(ratio);
                                ui.set_dl_stage_text(prog.stage.into());
                                ui.set_dl_detail_text(
                                    format!(
                                        "{} / {} 文件 · {:.2} MB/s",
                                        prog.completed_files, prog.total_files, speed_mb
                                    )
                                    .into(),
                                );
                            }
                        });
                    },
                )
                .await;
                let _ = tx.send((res, game_dir, custom));
            });

            let ui_weak_done = ui_weak.clone();
            let perform_scan = perform_scan.clone();
            let timer = Timer::default();
            let timer_rc = Rc::new(RefCell::new(Some(timer)));
            let timer_clone = timer_rc.clone();
            if let Some(t) = timer_rc.borrow().as_ref() {
                t.start(slint::TimerMode::Repeated, Duration::from_millis(80), move || {
                    if let Ok((res, game_dir, custom)) = rx.try_recv() {
                        if let Some(t) = timer_clone.borrow_mut().take() {
                            t.stop();
                        }
                        if let Some(ui) = ui_weak_done.upgrade() {
                            ui.set_dl_installing(false);
                            match res {
                                Ok(installed_path) => {
                                    ui.set_dl_progress(1.0);
                                    ui.set_dl_stage_text(format!("安装完成：{custom}").into());
                                    ui.set_dl_detail_text(
                                        format!("已隔离安装至 {}", installed_path.display()).into(),
                                    );
                                    ui.set_toast_message(
                                        format!("{custom} 安装完成！已自动刷新首页与版本列表")
                                            .into(),
                                    );
                                    perform_scan(game_dir);
                                }
                                Err(err) => {
                                    ui.set_dl_stage_text(format!("安装失败：{err}").into());
                                    ui.set_toast_message(format!("安装失败：{err}").into());
                                }
                            }
                        }
                    }
                });
            }
        }
    });

    // ==================== Modrinth Mods / Shaders / ResourcePacks Search & Download ====================
    ui.on_res_search({
        let ui_weak = ui.as_weak();
        let runtime = runtime.clone();
        let versions_state = versions_state.clone();
        let is_demo_state = is_demo_state.clone();
        move |subtab, query, match_instance| {
            let kind = match subtab {
                1 => ResourceKind::Mod,
                2 => ResourceKind::Shader,
                _ => ResourceKind::ResourcePack,
            };
            let (mc_filter, loader_filter) = if match_instance && !*is_demo_state.borrow() {
                ui_weak
                    .upgrade()
                    .and_then(|u| {
                        let idx = u.get_selected_version_index() as usize;
                        versions_state.borrow().get(idx).map(|v| {
                            (
                                Some(v.mc_version.clone()),
                                Some(v.loader.as_str().to_string()),
                            )
                        })
                    })
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };

            if let Some(ui) = ui_weak.upgrade() {
                ui.set_res_status_text(format!("正在搜索 Modrinth {}...", kind.label()).into());
            }

            let q = query.to_string();
            let (tx, rx) = std::sync::mpsc::channel();
            runtime.spawn(async move {
                let res = search_modrinth(
                    kind,
                    &q,
                    mc_filter.as_deref(),
                    loader_filter.as_deref(),
                    25,
                )
                .await;
                let _ = tx.send((res, kind));
            });

            let ui_weak_cb = ui_weak.clone();
            let timer = Timer::default();
            let timer_rc = Rc::new(RefCell::new(Some(timer)));
            let timer_clone = timer_rc.clone();
            if let Some(t) = timer_rc.borrow().as_ref() {
                t.start(slint::TimerMode::Repeated, Duration::from_millis(40), move || {
                    if let Ok((res, kind)) = rx.try_recv() {
                        if let Some(t) = timer_clone.borrow_mut().take() {
                            t.stop();
                        }
                        if let Some(ui) = ui_weak_cb.upgrade() {
                            match res {
                                Ok(hits) => {
                                    let count = hits.len();
                                    let items: Vec<UiResourceItem> = hits
                                        .into_iter()
                                        .map(|h| UiResourceItem {
                                            downloads: h.downloads_display().into(),
                                            project_id: h.project_id.into(),
                                            title: h.title.into(),
                                            description: h.description.into(),
                                            author: h.author.into(),
                                        })
                                        .collect();
                                    ui.set_res_items(ModelRc::new(VecModel::from(items)));
                                    ui.set_res_status_text(
                                        format!("找到 {count} 个 Modrinth {}", kind.label()).into(),
                                    );
                                }
                                Err(e) => {
                                    ui.set_res_status_text(format!("搜索失败：{e}").into());
                                }
                            }
                        }
                    }
                });
            }
        }
    });

    ui.on_res_download({
        let ui_weak = ui.as_weak();
        let runtime = runtime.clone();
        let downloader = downloader.clone();
        let active_instance_root = active_instance_root.clone();
        let versions_state = versions_state.clone();
        let is_demo_state = is_demo_state.clone();
        let current_game_dir = current_game_dir.clone();
        let temp_dir = portable_paths.downloads_temp_dir.clone();
        let perform_scan = perform_scan.clone();
        move |subtab, project_id, title| {
            let kind = match subtab {
                1 => ResourceKind::Mod,
                2 => ResourceKind::Shader,
                _ => ResourceKind::ResourcePack,
            };
            let instance_root = active_instance_root();
            let (mc_ver, loader) = if !*is_demo_state.borrow() {
                ui_weak
                    .upgrade()
                    .and_then(|u| {
                        let idx = u.get_selected_version_index() as usize;
                        versions_state.borrow().get(idx).map(|v| {
                            (
                                Some(v.mc_version.clone()),
                                Some(v.loader.as_str().to_string()),
                            )
                        })
                    })
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };

            if let Some(ui) = ui_weak.upgrade() {
                ui.set_dl_installing(true);
                ui.set_dl_progress(0.0);
                ui.set_dl_stage_text(format!("正在匹配并下载{}：{title}...", kind.label()).into());
                ui.set_dl_detail_text(
                    format!("落盘目标：{}", instance_root.join(kind.target_subdir()).display())
                        .into(),
                );
            }

            let dl = downloader.clone();
            let pid = project_id.to_string();
            let title_s = title.to_string();
            let tmp = temp_dir.clone();
            let game_dir = current_game_dir.borrow().clone();
            let ui_weak_prog = ui_weak.clone();
            let (tx, rx) = std::sync::mpsc::channel();

            runtime.spawn(async move {
                let ui_w_in = ui_weak_prog.clone();
                let res = download_modrinth_project(
                    &dl,
                    &pid,
                    kind,
                    mc_ver.as_deref(),
                    loader.as_deref(),
                    &instance_root,
                    &tmp,
                    move |prog| {
                        let ui_w = ui_w_in.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                let ratio = if prog.total_files == 0 {
                                    0.0
                                } else {
                                    prog.completed_files as f32 / prog.total_files as f32
                                };
                                let speed_mb = prog.speed_bytes_per_sec / (1024.0 * 1024.0);
                                ui.set_dl_progress(ratio);
                                ui.set_dl_stage_text(prog.stage.into());
                                ui.set_dl_detail_text(format!("{:.2} MB/s", speed_mb).into());
                            }
                        });
                    },
                )
                .await;
                let _ = tx.send((res, game_dir, title_s));
            });

            let ui_weak_done = ui_weak.clone();
            let perform_scan = perform_scan.clone();
            let timer = Timer::default();
            let timer_rc = Rc::new(RefCell::new(Some(timer)));
            let timer_clone = timer_rc.clone();
            if let Some(t) = timer_rc.borrow().as_ref() {
                t.start(slint::TimerMode::Repeated, Duration::from_millis(70), move || {
                    if let Ok((res, game_dir, title_s)) = rx.try_recv() {
                        if let Some(t) = timer_clone.borrow_mut().take() {
                            t.stop();
                        }
                        if let Some(ui) = ui_weak_done.upgrade() {
                            ui.set_dl_installing(false);
                            match res {
                                Ok(dest) => {
                                    ui.set_dl_progress(1.0);
                                    ui.set_dl_stage_text(format!("下载完成：{title_s}").into());
                                    ui.set_dl_detail_text(
                                        format!("已保存至 {}", dest.display()).into(),
                                    );
                                    ui.set_toast_message(format!("已下载 {title_s} 到当前版本目录").into());
                                    perform_scan(game_dir);
                                }
                                Err(e) => {
                                    ui.set_dl_stage_text(format!("下载失败：{e}").into());
                                    ui.set_toast_message(format!("下载失败：{e}").into());
                                }
                            }
                        }
                    }
                });
            }
        }
    });

    // Cold-start latency capture
    let first_frame_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let cold_holder = cold_start_ms_holder.clone();
        first_frame_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(0), move || {
            let elapsed_ms = process_start.elapsed().as_secs_f64() * 1000.0;
            *cold_holder.borrow_mut() = elapsed_ms;
            if let Some(ui) = ui_weak.upgrade() {
                let mem = current_process_memory();
                ui.set_cold_start_text(format!("{elapsed_ms:.0} ms").into());
                ui.set_working_set_text(format!("{:.1} MB", mem.working_set_mb).into());
                ui.set_private_bytes_text(format!("{:.1} MB", mem.private_bytes_mb).into());
            }
        });
    }

    // Automated benchmark mode (`--bench-startup`)
    let bench_timer = Timer::default();
    if bench_mode {
        let ui_weak = ui.as_weak();
        let cold_holder = cold_start_ms_holder.clone();
        bench_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(1200),
            move || {
                let mem = current_process_memory();
                let cold_ms = *cold_holder.borrow();
                let ver_count = ui_weak
                    .upgrade()
                    .map(|u| u.get_versions().row_count())
                    .unwrap_or(0);
                println!(
                    "BENCH_RESULT backend=\"{}\" cold_start_ms={:.1} working_set_mb={:.2} private_bytes_mb={:.2} versions={}",
                    active_renderer_label(),
                    cold_ms,
                    mem.working_set_mb,
                    mem.private_bytes_mb,
                    ver_count
                );
                let _ = slint::quit_event_loop();
            },
        );
    }

    ui.run()
}

fn to_home_slot(
    versions: &[VersionInfo],
    cfg: &PclrConfig,
    idx: usize,
    is_hero: bool,
) -> HomeCardSlot {
    if let Some(v) = versions.get(idx) {
        let count = cfg.launch_count(&v.name);
        let pinned = cfg.pinned_hero_version.as_deref() == Some(v.name.as_str());
        let subtitle = if is_hero {
            let iso = if v.isolated { "版本隔离已开启" } else { "共享游戏目录" };
            let extra = v
                .custom_info
                .as_deref()
                .map(|s| format!("\n{s}"))
                .unwrap_or_default();
            format!("{iso} · {} 个启用 Mod{}", v.enabled_mods, extra)
        } else {
            format!(
                "{} {} · {} Mod",
                v.loader.as_str(),
                v.mc_version,
                v.enabled_mods
            )
        };

        let tag = if is_hero {
            if pinned {
                format!("{} {} · 已钉选", v.loader.as_str(), v.mc_version)
            } else if count > 0 {
                format!("{} {} · 启动 {count} 次", v.loader.as_str(), v.mc_version)
            } else {
                format!("{} {} · 最高频", v.loader.as_str(), v.mc_version)
            }
        } else if count > 0 {
            format!("启动 {count} 次")
        } else if v.isolated {
            "版本隔离".to_string()
        } else {
            v.loader.as_str().to_string()
        };

        HomeCardSlot {
            title: v.name.clone().into(),
            subtitle: subtitle.into(),
            tag: tag.into(),
            version_index: idx as i32,
            empty: false,
        }
    } else {
        HomeCardSlot {
            title: if is_hero { "暂无已安装版本" } else { "空闲常用槽位" }.into(),
            subtitle: if is_hero {
                "前往「下载」安装新版本，或放入 .minecraft\\versions"
            } else {
                "按启动频次自动填充"
            }
            .into(),
            tag: "".into(),
            version_index: -1,
            empty: true,
        }
    }
}

fn apply_versions_to_ui(
    ui: &MainWindow,
    versions: &[VersionInfo],
    cfg: &PclrConfig,
    selected_idx: i32,
) {
    let items: Vec<UiVersionItem> = versions
        .iter()
        .map(|v| UiVersionItem {
            name: v.name.clone().into(),
            mc_version: v.mc_version.clone().into(),
            loader: v.loader.as_str().into(),
            isolated: v.isolated,
            starred: v.starred,
            pinned_hero: cfg.pinned_hero_version.as_deref() == Some(v.name.as_str()),
            launch_count: cfg.launch_count(&v.name) as i32,
            mods_summary: format!("{} 个启用 Mod / {} 个禁用", v.enabled_mods, v.disabled_mods)
                .into(),
            custom_info: v.custom_info.clone().unwrap_or_default().into(),
            has_pcl_ini: v.has_pcl_ini,
            dir_path: v.dir.to_string_lossy().as_ref().into(),
        })
        .collect();

    ui.set_versions(ModelRc::new(VecModel::from(items)));

    // Populate 1 Hero + 6 Frequent Launch Bento Cards
    ui.set_hero_slot(to_home_slot(versions, cfg, 0, true));
    ui.set_freq_1(to_home_slot(versions, cfg, 1, false));
    ui.set_freq_2(to_home_slot(versions, cfg, 2, false));
    ui.set_freq_3(to_home_slot(versions, cfg, 3, false));
    ui.set_freq_4(to_home_slot(versions, cfg, 4, false));
    ui.set_freq_5(to_home_slot(versions, cfg, 5, false));
    ui.set_freq_6(to_home_slot(versions, cfg, 6, false));

    let clamped = if versions.is_empty() {
        0
    } else {
        (selected_idx as usize).min(versions.len() - 1)
    };
    ui.set_selected_version_index(clamped as i32);
    if let Some(v) = versions.get(clamped) {
        ui.set_selected_version_name(v.name.clone().into());
        ui.set_selected_version_meta(
            format!(
                "{} {} · {}",
                v.loader.as_str(),
                v.mc_version,
                if v.isolated { "版本隔离" } else { "共享目录" }
            )
            .into(),
        );
    }
}

fn demo_versions(base: &std::path::Path) -> Vec<VersionInfo> {
    vec![
        VersionInfo {
            name: "1.21.4 Fabric 生电服".into(),
            dir: base.join("versions").join("1.21.4 Fabric 生电服"),
            mc_version: "1.21.4".into(),
            loader: LoaderKind::Fabric,
            isolated: true,
            starred: true,
            custom_info: Some("Sodium + Lithium + 投影模组 · 主推常玩".into()),
            enabled_mods: 42,
            disabled_mods: 3,
            has_pcl_ini: true,
        },
        VersionInfo {
            name: "1.21.1 机械动力".into(),
            dir: base.join("versions").join("1.21.1 机械动力"),
            mc_version: "1.21.1".into(),
            loader: LoaderKind::NeoForge,
            isolated: true,
            starred: true,
            custom_info: Some("与朋友联机整合包".into()),
            enabled_mods: 138,
            disabled_mods: 5,
            has_pcl_ini: true,
        },
        VersionInfo {
            name: "1.20.1 惊变生存".into(),
            dir: base.join("versions").join("1.20.1 惊变生存"),
            mc_version: "1.20.1".into(),
            loader: LoaderKind::Forge,
            isolated: true,
            starred: false,
            custom_info: None,
            enabled_mods: 96,
            disabled_mods: 2,
            has_pcl_ini: true,
        },
        VersionInfo {
            name: "1.21.4 纯净原版".into(),
            dir: base.join("versions").join("1.21.4 纯净原版"),
            mc_version: "1.21.4".into(),
            loader: LoaderKind::Vanilla,
            isolated: false,
            starred: false,
            custom_info: None,
            enabled_mods: 0,
            disabled_mods: 0,
            has_pcl_ini: false,
        },
        VersionInfo {
            name: "1.20.4 光影建筑".into(),
            dir: base.join("versions").join("1.20.4 光影建筑"),
            mc_version: "1.20.4".into(),
            loader: LoaderKind::Fabric,
            isolated: true,
            starred: false,
            custom_info: Some("Iris + Complementary".into()),
            enabled_mods: 28,
            disabled_mods: 1,
            has_pcl_ini: true,
        },
        VersionInfo {
            name: "1.19.2 暮色森林".into(),
            dir: base.join("versions").join("1.19.2 暮色森林"),
            mc_version: "1.19.2".into(),
            loader: LoaderKind::Forge,
            isolated: true,
            starred: false,
            custom_info: None,
            enabled_mods: 64,
            disabled_mods: 0,
            has_pcl_ini: true,
        },
        VersionInfo {
            name: "1.12.2 工业经典".into(),
            dir: base.join("versions").join("1.12.2 工业经典"),
            mc_version: "1.12.2".into(),
            loader: LoaderKind::Forge,
            isolated: true,
            starred: false,
            custom_info: None,
            enabled_mods: 85,
            disabled_mods: 4,
            has_pcl_ini: true,
        },
    ]
}
