use crate::driver_icon::brand_icon;
use db_client::{
    ConnectionConfig, ConnectionId, DatabaseDriver, KubernetesRelayCommandKind,
    KubernetesTargetKind, KubernetesTunnelModeKind, SaslMechanism, SshAuthMethod, SslMode,
    kubernetes_tunnel_caveat,
};
use editor::Editor;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Pixels, Render,
    ScrollHandle, Size, Subscription, TitlebarOptions, WeakEntity, Window, WindowBounds,
    WindowOptions, point,
};
use platform_title_bar::PlatformTitleBar;
use settings::Settings;
use ui::{
    Button, ButtonCommon, ButtonStyle, Checkbox, Icon, IconName, Label, LabelSize, ScrollAxes,
    Scrollbars, ToggleState, WithScrollbar, cyberpunk, prelude::*,
};
use util::ResultExt as _;
use uuid::Uuid;
use workspace::{Item, Workspace, client_side_decorations, item::ItemEvent};

const FOLDER_PLACEHOLDER: &str = "Folder (optional)";
const COLOR_PLACEHOLDER: &str = "#rrggbb (optional)";

/// Parses a `#rrggbb` hex string to an RGB triple `(r, g, b)` in 0–255.
/// Returns `None` for invalid or empty input.
fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}

fn rgb_to_u32(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// Named environment color presets. The hex is what gets stored in
/// `ConnectionConfig::env_color`; the label is what the user picks by.
pub(crate) const ENV_COLOR_PRESETS: &[(&str, &str)] = &[
    ("Local", "#3fb950"),
    ("Development", "#2dd4bf"),
    ("Staging", "#d29922"),
    ("Production", "#f85149"),
    ("Neutral", "#8b949e"),
];

#[derive(Clone)]
enum TestState {
    Idle,
    Testing,
    Success,
    Failure(String),
}
/// The name this window's remembered placement is stored under.
const REMEMBERED_AS: &str = "database-connection";

/// Small enough to be pushed aside, large enough that the form still has a
/// column beside the list of databases rather than one word a line.
const SMALLEST_SIZE: Size<Pixels> = Size {
    width: px(640.),
    height: px(420.),
};

/// Opens the connection form in a window of the reader's own: it is moved and
/// sized like any other, and the editor stays readable behind it.
///
/// `editing` is the connection being changed, or `None` for one that is not
/// written down yet. `on_confirm` is handed what the form was filled in with
/// once Save is pressed.
pub fn open_window(
    workspace: WeakEntity<Workspace>,
    editing: Option<ConnectionConfig>,
    cx: &mut App,
    on_confirm: impl FnOnce(ConnectionConfig, &mut App) + 'static,
) {
    // One window over one connection. A second over the same one would write it
    // from two forms and the later save would quietly win, so an open one is
    // brought forward instead. A window belonging to another editor window is
    // somebody else's and is left where it is.
    let asked_for = workspace.entity_id();
    let about = editing.as_ref().map(|config| config.id);
    // Deferred to get the workspace off the stack: the click that led here is
    // still updating it, and opening a window reads it again. Everything else
    // waits until then as well, so two asks in one frame cannot both decide that
    // there is no window yet and open one each.
    cx.defer(move |cx| {
        if workspace.upgrade().is_none() {
            return;
        }
        if let Some(open_already) = window_over(asked_for, about, cx) {
            open_already
                .update(cx, |view, window, cx| {
                    window.activate_window();
                    view.focus_handle.clone().focus(window, cx);
                })
                .log_err();
            return;
        }
        let form = (asked_for, about);
        if !cx.default_global::<FormsOpening>().0.insert(form) {
            return;
        }

        let bounds = where_to_open(cx);
        let app_id = release_channel::ReleaseChannel::global(cx).app_id();
        let decorations = match std::env::var("ZED_WINDOW_DECORATIONS") {
            Ok(asked) if asked == "server" => gpui::WindowDecorations::Server,
            Ok(asked) if asked == "client" => gpui::WindowDecorations::Client,
            _ => match workspace::WorkspaceSettings::get_global(cx).window_decorations {
                settings::WindowDecorations::Server => gpui::WindowDecorations::Server,
                settings::WindowDecorations::Client => gpui::WindowDecorations::Client,
            },
        };
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some(match about {
                    Some(_) => "Zed — Edit connection".into(),
                    None => "Zed — New connection".into(),
                }),
                appears_transparent: true,
                traffic_light_position: Some(point(px(12.), px(12.))),
            }),
            focus: true,
            show: true,
            is_movable: true,
            kind: gpui::WindowKind::Normal,
            window_background: cx.theme().window_background_appearance(),
            app_id: Some(app_id.to_owned()),
            window_decorations: Some(decorations),
            window_min_size: Some(SMALLEST_SIZE),
            window_bounds: Some(bounds),
            ..Default::default()
        };
        let opened = cx.open_window(options, move |window, cx| {
            cx.new(|cx| {
                ConnectionView::for_a_window(editing.as_ref(), workspace, window, cx)
                    .with_on_confirm(on_confirm)
            })
        });
        cx.spawn(async move |cx| {
            let opened = opened.await;
            cx.update(|cx| cx.default_global::<FormsOpening>().0.remove(&form));
            if let Some(handle) = opened.log_err() {
                handle
                    .update(cx, |view, window, cx| {
                        window.activate_window();
                        view.focus_handle.clone().focus(window, cx);
                    })
                    .log_err();
            }
        })
        .detach();
    });
}

/// The forms whose window has been asked for and is not on screen yet. Opening
/// a window takes a few turns of the event loop, and until it is there
/// [`window_over`] cannot see it: a second ask would open a second form.
#[derive(Default)]
struct FormsOpening(collections::HashSet<(gpui::EntityId, Option<ConnectionId>)>);

impl gpui::Global for FormsOpening {}

/// The form already open over this editor window for this connection, if there
/// is one. Two forms over one connection would write it from both and the later
/// save would quietly win. A form over another connection, or over another
/// editor window, is somebody else's and is left where it is.
fn window_over(
    workspace: gpui::EntityId,
    about: Option<ConnectionId>,
    cx: &App,
) -> Option<gpui::WindowHandle<ConnectionView>> {
    cx.windows().into_iter().find_map(|window| {
        let handle = window.downcast::<ConnectionView>()?;
        let same_form = handle.read(cx).ok().is_some_and(|view| {
            view.about == about
                && view
                    .workspace
                    .as_ref()
                    .is_some_and(|editor| editor.entity_id() == workspace)
        });
        same_form.then_some(handle)
    })
}

/// Where it was left, if that screen is still there and still holds it;
/// Where it was left, if that screen is still there and still holds it;
/// otherwise nearly the whole screen, so every field is in view at once.
fn where_to_open(cx: &mut App) -> WindowBounds {
    workspace::remembered_window::where_to_open(REMEMBERED_AS, cx)
}

pub struct ConnectionView {
    focus_handle: FocusHandle,
    title: SharedString,
    selected_driver: DatabaseDriver,
    /// Narrows the list of databases.
    driver_filter_editor: Entity<Editor>,
    driver_list_scroll: ScrollHandle,
    form_scroll: ScrollHandle,
    label_editor: Entity<Editor>,
    host_editor: Entity<Editor>,
    port_editor: Entity<Editor>,
    username_editor: Entity<Editor>,
    password_editor: Entity<Editor>,
    database_editor: Entity<Editor>,
    folder_editor: Entity<Editor>,
    color_editor: Entity<Editor>,
    auto_connect: bool,
    read_only: bool,
    deprecated: bool,
    /// Carried through rather than edited here: the value belongs to the
    /// connection and is set in the connections file, and losing it every time
    /// somebody opened this dialog would quietly turn the guard off.
    transaction_idle_minutes: u64,
    row_stall_editor: Entity<Editor>,
    use_ssh: bool,
    ssh_host_editor: Entity<Editor>,
    ssh_port_editor: Entity<Editor>,
    ssh_username_editor: Entity<Editor>,
    ssh_key_path_editor: Entity<Editor>,
    ssh_auth_method: SshAuthMethod,
    ssh_password_editor: Entity<Editor>,
    ssl_mode: SslMode,
    /// Whether the reader picked the SSL mode, rather than it being the
    /// driver's default; only a default follows a change of driver.
    ssl_mode_chosen: bool,
    sasl_mechanism: SaslMechanism,
    ssl_ca_path_editor: Entity<Editor>,
    ssl_client_cert_path_editor: Entity<Editor>,
    ssl_client_key_path_editor: Entity<Editor>,
    warehouse_editor: Entity<Editor>,
    role_editor: Entity<Editor>,
    credentials_path_editor: Entity<Editor>,
    billing_project_editor: Entity<Editor>,
    billing_cap_editor: Entity<Editor>,
    use_kubernetes_tunnel: bool,
    k8s_context_editor: Entity<Editor>,
    k8s_namespace_editor: Entity<Editor>,
    k8s_kubeconfig_path_editor: Entity<Editor>,
    k8s_tunnel_mode: KubernetesTunnelModeKind,
    k8s_relay_command: KubernetesRelayCommandKind,
    k8s_target_kind: KubernetesTargetKind,
    k8s_target_name_editor: Entity<Editor>,
    test_state: TestState,
    /// The editor window this form was opened from, when it has a window of its
    /// own. Left unset for a form put in a pane by hand.
    workspace: Option<WeakEntity<Workspace>>,
    /// The connection being changed, or `None` for one that is not written down
    /// yet. A second ask for the same one reaches this window rather than opening
    /// another over it.
    about: Option<ConnectionId>,
    /// The bar the window is dragged by, and which carries its buttons. macOS
    /// draws its own, so there is nothing to put there.
    title_bar: Option<Entity<PlatformTitleBar>>,
    /// A drag delivers a bounds change a frame; the last one is what is kept.
    remembering_bounds: Option<gpui::Task<()>>,
    _subscriptions: Vec<Subscription>,
    pub on_confirm: Option<Box<dyn FnOnce(ConnectionConfig, &mut App)>>,
}

impl ConnectionView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let make_editor = |placeholder: &'static str,
                           initial: &str,
                           window: &mut Window,
                           cx: &mut Context<ConnectionView>| {
            let initial = initial.to_string();
            cx.new(|cx| {
                let mut ed = Editor::single_line(window, cx);
                ed.set_placeholder_text(placeholder, window, cx);
                if !initial.is_empty() {
                    ed.set_text(initial, window, cx);
                }
                ed
            })
        };

        let focus_handle = cx.focus_handle();
        let driver_filter_editor = make_editor(DRIVER_FILTER_PLACEHOLDER, "", window, cx);
        let label_editor = make_editor("Connection name (optional)", "", window, cx);
        let host_editor = make_editor("Host / IP", "127.0.0.1", window, cx);
        let port_editor = make_editor("Port", "3306", window, cx);
        let row_stall_editor = make_editor(
            "Seconds",
            &db_client::ConnectionConfig::default()
                .row_stall_seconds
                .to_string(),
            window,
            cx,
        );
        let username_editor = make_editor("Username", "root", window, cx);
        let password_editor = make_editor("Password", "", window, cx);
        password_editor.update(cx, |editor, cx| editor.set_masked(true, cx));
        let database_editor = make_editor("Database (optional)", "", window, cx);
        let folder_editor = make_editor(FOLDER_PLACEHOLDER, "", window, cx);
        let color_editor = make_editor(COLOR_PLACEHOLDER, "", window, cx);
        let ssh_host_editor = make_editor("SSH Host / IP", "", window, cx);
        let ssh_port_editor = make_editor("SSH Port", "22", window, cx);
        let ssh_username_editor = make_editor("SSH Username", "", window, cx);
        let ssh_key_path_editor = make_editor("~/.ssh/id_rsa", "", window, cx);
        let ssh_password_editor = make_editor("SSH Password", "", window, cx);
        ssh_password_editor.update(cx, |editor, cx| editor.set_masked(true, cx));
        let ssl_ca_path_editor = make_editor("CA Certificate Path (optional)", "", window, cx);
        let ssl_client_cert_path_editor =
            make_editor("Client Certificate Path (optional)", "", window, cx);
        let ssl_client_key_path_editor = make_editor("Client Key Path (optional)", "", window, cx);
        let warehouse_editor = make_editor(WAREHOUSE_PLACEHOLDER, "", window, cx);
        let role_editor = make_editor(ROLE_PLACEHOLDER, "", window, cx);
        let credentials_path_editor = make_editor(CREDENTIALS_PLACEHOLDER, "", window, cx);
        let billing_project_editor = make_editor(BILLING_PROJECT_PLACEHOLDER, "", window, cx);
        let billing_cap_editor = make_editor(
            "GiB",
            &db_client::ConnectionConfig::default()
                .billing_cap_gibibytes
                .to_string(),
            window,
            cx,
        );
        let k8s_context_editor = make_editor("Kubeconfig Context", "", window, cx);
        let k8s_namespace_editor = make_editor("Namespace", "default", window, cx);
        let k8s_kubeconfig_path_editor = make_editor(
            "Kubeconfig Path (optional, defaults to ~/.kube/config)",
            "",
            window,
            cx,
        );
        let k8s_target_name_editor = make_editor("Pod or Service name", "", window, cx);

        Self {
            focus_handle,
            title: "New Connection".into(),
            selected_driver: DatabaseDriver::MySQL,
            driver_filter_editor,
            driver_list_scroll: ScrollHandle::new(),
            form_scroll: ScrollHandle::new(),
            label_editor,
            host_editor,
            port_editor,
            username_editor,
            password_editor,
            database_editor,
            folder_editor,
            color_editor,
            auto_connect: true,
            read_only: false,
            deprecated: false,
            transaction_idle_minutes: db_client::ConnectionConfig::default()
                .transaction_idle_minutes,
            row_stall_editor,
            use_ssh: false,
            ssh_host_editor,
            ssh_port_editor,
            ssh_username_editor,
            ssh_key_path_editor,
            ssh_auth_method: SshAuthMethod::KeyFile,
            ssh_password_editor,
            ssl_mode: DatabaseDriver::MySQL.default_ssl_mode(),
            ssl_mode_chosen: false,
            sasl_mechanism: SaslMechanism::None,
            ssl_ca_path_editor,
            ssl_client_cert_path_editor,
            ssl_client_key_path_editor,
            warehouse_editor,
            role_editor,
            credentials_path_editor,
            billing_project_editor,
            billing_cap_editor,
            use_kubernetes_tunnel: false,
            k8s_context_editor,
            k8s_namespace_editor,
            k8s_kubeconfig_path_editor,
            k8s_tunnel_mode: KubernetesTunnelModeKind::PortForward,
            k8s_relay_command: KubernetesRelayCommandKind::Socat,
            k8s_target_kind: KubernetesTargetKind::Pod,
            k8s_target_name_editor,
            test_state: TestState::Idle,
            workspace: None,
            about: None,
            title_bar: None,
            remembering_bounds: None,
            _subscriptions: Vec::new(),
            on_confirm: None,
        }
    }

    pub fn new_with_config(
        config: &ConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let make_editor = |placeholder: &'static str,
                           initial: &str,
                           window: &mut Window,
                           cx: &mut Context<ConnectionView>| {
            let initial = initial.to_string();
            cx.new(|cx| {
                let mut ed = Editor::single_line(window, cx);
                ed.set_placeholder_text(placeholder, window, cx);
                if !initial.is_empty() {
                    ed.set_text(initial, window, cx);
                }
                ed
            })
        };

        let focus_handle = cx.focus_handle();
        let label_editor = make_editor("Connection name (optional)", &config.label, window, cx);
        let host_editor = make_editor("Host / IP", &config.host, window, cx);
        let port_str = if config.port > 0 {
            config.port.to_string()
        } else {
            String::new()
        };
        let port_editor = make_editor("Port", &port_str, window, cx);
        let row_stall_editor =
            make_editor("Seconds", &config.row_stall_seconds.to_string(), window, cx);
        let username_editor = make_editor("Username", &config.username, window, cx);
        let password_editor = make_editor("Password", &config.password, window, cx);
        password_editor.update(cx, |editor, cx| editor.set_masked(true, cx));
        let db_initial = config.database.as_deref().unwrap_or("");
        let database_editor = make_editor("Database (optional)", db_initial, window, cx);
        let folder_editor = make_editor(
            FOLDER_PLACEHOLDER,
            config.folder.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let color_editor = make_editor(
            COLOR_PLACEHOLDER,
            config.env_color.as_deref().unwrap_or(""),
            window,
            cx,
        );

        let use_ssh = config.uses_ssh();
        let ssh_host_editor = make_editor(
            "SSH Host / IP",
            config.ssh_host.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let ssh_port_str = config.ssh_port.to_string();
        let ssh_port_editor = make_editor("SSH Port", &ssh_port_str, window, cx);
        let ssh_username_editor = make_editor(
            "SSH Username",
            config.ssh_username.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let ssh_key_path_editor = make_editor(
            "~/.ssh/id_rsa",
            config.ssh_private_key_path.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let ssh_password_editor = make_editor("SSH Password", &config.ssh_password, window, cx);
        ssh_password_editor.update(cx, |editor, cx| editor.set_masked(true, cx));
        let ssl_ca_path_editor = make_editor(
            "CA Certificate Path (optional)",
            config.ssl_ca_path.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let ssl_client_cert_path_editor = make_editor(
            "Client Certificate Path (optional)",
            config.ssl_client_cert_path.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let ssl_client_key_path_editor = make_editor(
            "Client Key Path (optional)",
            config.ssl_client_key_path.as_deref().unwrap_or(""),
            window,
            cx,
        );

        let warehouse_editor = make_editor(
            WAREHOUSE_PLACEHOLDER,
            config.warehouse.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let role_editor = make_editor(
            ROLE_PLACEHOLDER,
            config.role.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let credentials_path_editor = make_editor(
            CREDENTIALS_PLACEHOLDER,
            config.credentials_path.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let billing_project_editor = make_editor(
            BILLING_PROJECT_PLACEHOLDER,
            config.billing_project.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let billing_cap_editor =
            make_editor("GiB", &config.billing_cap_gibibytes.to_string(), window, cx);

        let use_kubernetes_tunnel = config.uses_kubernetes_tunnel();
        let k8s_context_editor = make_editor(
            "Kubeconfig Context",
            config.k8s_context.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let k8s_namespace_editor = make_editor("Namespace", &config.k8s_namespace, window, cx);
        let k8s_kubeconfig_path_editor = make_editor(
            "Kubeconfig Path (optional, defaults to ~/.kube/config)",
            config.k8s_kubeconfig_path.as_deref().unwrap_or(""),
            window,
            cx,
        );
        let k8s_target_name_editor =
            make_editor("Pod or Service name", &config.k8s_target_name, window, cx);

        Self {
            focus_handle,
            title: "Edit Connection".into(),
            selected_driver: config.driver,
            driver_filter_editor: make_editor(DRIVER_FILTER_PLACEHOLDER, "", window, cx),
            driver_list_scroll: scrolled_to(config.driver),
            form_scroll: ScrollHandle::new(),
            label_editor,
            host_editor,
            port_editor,
            username_editor,
            password_editor,
            database_editor,
            folder_editor,
            color_editor,
            auto_connect: config.auto_connect,
            read_only: config.read_only,
            deprecated: config.deprecated,
            transaction_idle_minutes: config.transaction_idle_minutes,
            row_stall_editor,
            use_ssh,
            ssh_host_editor,
            ssh_port_editor,
            ssh_username_editor,
            ssh_key_path_editor,
            ssh_auth_method: config.ssh_auth_method,
            ssh_password_editor,
            ssl_mode: config.ssl_mode,
            ssl_mode_chosen: true,
            sasl_mechanism: config.sasl_mechanism,
            ssl_ca_path_editor,
            ssl_client_cert_path_editor,
            ssl_client_key_path_editor,
            warehouse_editor,
            role_editor,
            credentials_path_editor,
            billing_project_editor,
            billing_cap_editor,
            use_kubernetes_tunnel,
            k8s_context_editor,
            k8s_namespace_editor,
            k8s_kubeconfig_path_editor,
            k8s_tunnel_mode: config.k8s_tunnel_mode,
            k8s_relay_command: config.k8s_relay_command,
            k8s_target_kind: config.k8s_target_kind,
            k8s_target_name_editor,
            test_state: TestState::Idle,
            workspace: None,
            about: None,
            title_bar: None,
            remembering_bounds: None,
            _subscriptions: Vec::new(),
            on_confirm: None,
        }
    }

    /// The form as the root view of a window of its own. It remembers which
    /// editor window asked for it and which connection it is about, so a second
    /// ask reaches this window instead of opening another over the same
    /// connection.
    fn for_a_window(
        editing: Option<&ConnectionConfig>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = match editing {
            Some(config) => Self::new_with_config(config, window, cx),
            None => Self::new(window, cx),
        };
        view.about = editing.map(|config| config.id);
        view.title_bar = (!cfg!(target_os = "macos"))
            .then(|| cx.new(|cx| PlatformTitleBar::new("connection-view-title-bar", cx)));
        let mut subscriptions = vec![
            cx.observe_window_bounds(window, |view, window, cx| {
                view.remember_where_it_was_left(window, cx);
            }),
            // Only a window can say which appearance it was given, and the
            // application-wide guess can differ from it. Without this the window
            // opens light in front of a dark editor.
            cx.observe_window_appearance(window, |_, window, cx| {
                *theme::SystemAppearance::global_mut(cx) =
                    theme::SystemAppearance(window.appearance().into());
                theme_settings::reload_theme(cx);
                theme_settings::reload_icon_theme(cx);
            }),
        ];
        // The form writes one editor window's connections. When that window goes,
        // so does this one -- a form left behind saves into a project nobody has
        // open any more. A view put in a pane is not its window's root, and
        // removing the window there would close the editor itself.
        if let Some(alive) = workspace.upgrade() {
            subscriptions.push(cx.observe_release_in(&alive, window, |_, _, window, _| {
                if window.window_handle().downcast::<Self>().is_some() {
                    window.remove_window();
                }
            }));
        }
        view.workspace = Some(workspace);
        view._subscriptions = subscriptions;
        view
    }

    fn remember_where_it_was_left(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.remembering_bounds.is_some() {
            return;
        }
        self.remembering_bounds = Some(cx.spawn_in(window, async move |view, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(100))
                .await;
            view.update_in(cx, |view, window, cx| {
                view.remembering_bounds.take();
                // A maximized or fullscreen window has no placement worth
                // keeping: it would come back as a window the reader never sized.
                if let WindowBounds::Windowed(bounds) = window.inner_window_bounds()
                    && let Some(display) = window.display(cx).and_then(|it| it.uuid().ok())
                {
                    workspace::remembered_window::remember(
                        REMEMBERED_AS,
                        bounds,
                        display.to_string(),
                        cx,
                    );
                }
            })
            .log_err();
        }));
    }

    /// Closing is closing the window: the form is the reader's own now, not a tab
    /// over the editor.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A view put in a pane by hand has no window of its own to remove, and
        // the tab is closed the way any tab is.
        match window.window_handle().downcast::<Self>() {
            Some(_) => window.remove_window(),
            None => cx.emit(DismissEvent),
        }
    }

    pub fn with_on_confirm(
        mut self,
        callback: impl FnOnce(ConnectionConfig, &mut App) + 'static,
    ) -> Self {
        self.on_confirm = Some(Box::new(callback));
        self
    }

    fn run_test_connection(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.build_config(cx) else {
            self.test_state = TestState::Failure("Enter a host first.".to_string());
            cx.notify();
            return;
        };
        self.test_state = TestState::Testing;
        cx.notify();
        let task = crate::store::test_connection(config, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.test_state = match result {
                    Ok(()) => TestState::Success,
                    Err(error) => TestState::Failure(error.to_string()),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_driver(&mut self, driver: DatabaseDriver, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_driver == driver {
            return;
        }
        // Only a mode the reader has not chosen follows the driver.
        if !self.ssl_mode_chosen {
            self.ssl_mode = driver.default_ssl_mode();
        }
        // Nor does an address the reader typed.
        if Self::read_text(&self.host_editor, cx) == self.selected_driver.default_host() {
            self.host_editor.update(cx, |editor, cx| {
                editor.set_text(driver.default_host(), window, cx);
            });
        }
        if Self::read_text(&self.username_editor, cx) == default_username(self.selected_driver) {
            self.username_editor.update(cx, |editor, cx| {
                editor.set_text(default_username(driver), window, cx);
            });
        }
        self.selected_driver = driver;
        let default_port = driver.default_port().to_string();
        self.port_editor.update(cx, |ed, cx| {
            ed.set_text(default_port, window, cx);
        });
        cx.notify();
    }

    /// How long this connection waits between rows, as the reader typed it.
    ///
    /// Anything that is not a number falls back to the default rather than to
    /// no limit at all: a typo should not quietly turn the guard off.
    fn row_stall_seconds(&self, cx: &App) -> u64 {
        Self::read_text(&self.row_stall_editor, cx)
            .trim()
            .parse()
            .unwrap_or_else(|_| db_client::ConnectionConfig::default().row_stall_seconds)
    }

    /// The most a query may be billed for. A typo falls back to the default, not to
    /// no limit at all.
    fn billing_cap_gibibytes(&self, cx: &App) -> u64 {
        Self::read_text(&self.billing_cap_editor, cx)
            .trim()
            .parse()
            .unwrap_or_else(|_| db_client::ConnectionConfig::default().billing_cap_gibibytes)
    }

    fn read_text(editor: &Entity<Editor>, cx: &App) -> String {
        editor.read(cx).text(cx)
    }

    pub fn build_config(&self, cx: &App) -> Option<ConnectionConfig> {
        let label_raw = Self::read_text(&self.label_editor, cx);
        let driver = self.selected_driver;

        let folder_raw = Self::read_text(&self.folder_editor, cx);
        let folder_trimmed = folder_raw.trim();
        let folder = if folder_trimmed.is_empty() {
            None
        } else {
            Some(folder_trimmed.to_string())
        };

        let color_raw = Self::read_text(&self.color_editor, cx);
        let env_color = if parse_hex_color(color_raw.trim()).is_some() {
            let normalized = format!(
                "#{}",
                color_raw.trim().trim_start_matches('#').to_lowercase()
            );
            Some(normalized)
        } else {
            None
        };

        let ssh_host = if self.use_ssh {
            let h = Self::read_text(&self.ssh_host_editor, cx);
            if h.is_empty() { None } else { Some(h) }
        } else {
            None
        };
        let ssh_port: u16 = if self.use_ssh {
            Self::read_text(&self.ssh_port_editor, cx)
                .parse()
                .unwrap_or(22)
        } else {
            22
        };
        let ssh_username = if self.use_ssh {
            let u = Self::read_text(&self.ssh_username_editor, cx);
            if u.is_empty() { None } else { Some(u) }
        } else {
            None
        };
        let ssh_private_key_path = if self.use_ssh {
            let k = Self::read_text(&self.ssh_key_path_editor, cx);
            if k.is_empty() { None } else { Some(k) }
        } else {
            None
        };
        let ssh_password = if self.use_ssh {
            Self::read_text(&self.ssh_password_editor, cx)
        } else {
            String::new()
        };
        let ssh_auth_method = self.ssh_auth_method;

        let ssl_mode = self.ssl_mode;
        let non_empty = |text: String| if text.is_empty() { None } else { Some(text) };
        let ssl_ca_path = non_empty(Self::read_text(&self.ssl_ca_path_editor, cx));
        let ssl_client_cert_path =
            non_empty(Self::read_text(&self.ssl_client_cert_path_editor, cx));
        let ssl_client_key_path = non_empty(Self::read_text(&self.ssl_client_key_path_editor, cx));

        // A field that this kind of server does not have is not saved with it.
        let is_snowflake = driver == DatabaseDriver::Snowflake;
        let is_bigquery = driver == DatabaseDriver::BigQuery;
        let own_setting = |belongs: bool, editor: &Entity<Editor>| {
            belongs
                .then(|| Self::read_text(editor, cx).trim().to_string())
                .filter(|text| !text.is_empty())
        };
        let warehouse = own_setting(is_snowflake, &self.warehouse_editor);
        let role = own_setting(is_snowflake, &self.role_editor);
        let credentials_path =
            own_setting(is_snowflake || is_bigquery, &self.credentials_path_editor);
        let billing_project = own_setting(is_bigquery, &self.billing_project_editor);
        let billing_cap_gibibytes = self.billing_cap_gibibytes(cx);
        let sasl_mechanism = if driver == DatabaseDriver::Kafka {
            self.sasl_mechanism
        } else {
            SaslMechanism::None
        };

        let k8s_context = if self.use_kubernetes_tunnel {
            let c = Self::read_text(&self.k8s_context_editor, cx);
            if c.is_empty() { None } else { Some(c) }
        } else {
            None
        };
        let k8s_namespace = {
            let n = Self::read_text(&self.k8s_namespace_editor, cx);
            if n.is_empty() {
                "default".to_string()
            } else {
                n
            }
        };
        let k8s_kubeconfig_path = non_empty(Self::read_text(&self.k8s_kubeconfig_path_editor, cx));
        let k8s_tunnel_mode = self.k8s_tunnel_mode;
        let k8s_relay_command = self.k8s_relay_command;
        let k8s_target_kind = self.k8s_target_kind;
        let k8s_target_name = Self::read_text(&self.k8s_target_name_editor, cx);

        if driver.is_file_based() {
            let path = Self::read_text(&self.host_editor, cx);
            if path.is_empty() && !driver.runs_in_memory() {
                return None;
            }
            let label = if label_raw.is_empty() && path.is_empty() {
                format!("{driver} in memory")
            } else if label_raw.is_empty() {
                std::path::Path::new(&path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&path)
                    .to_string()
            } else {
                label_raw
            };
            return Some(ConnectionConfig {
                id: Uuid::new_v4(),
                label,
                driver,
                host: path,
                port: 0,
                username: String::new(),
                password: String::new(),
                database: None,
                auto_connect: self.auto_connect,
                ssh_host,
                ssh_port,
                ssh_username,
                ssh_private_key_path,
                ssh_auth_method,
                ssh_password,
                ssl_mode,
                ssl_ca_path,
                ssl_client_cert_path,
                ssl_client_key_path,
                k8s_context,
                k8s_namespace,
                k8s_kubeconfig_path,
                k8s_tunnel_mode,
                k8s_relay_command,
                k8s_target_kind,
                k8s_target_name,
                folder,
                folder_id: None,
                order: 0,
                env_color,
                read_only: self.read_only,
                deprecated: self.deprecated,
                transaction_idle_minutes: self.transaction_idle_minutes,
                row_stall_seconds: self.row_stall_seconds(cx),
                warehouse,
                role,
                credentials_path,
                billing_project,
                billing_cap_gibibytes,
                sasl_mechanism,
            });
        }

        let host = Self::read_text(&self.host_editor, cx);
        let port_str = Self::read_text(&self.port_editor, cx);
        let username = match FieldLabels::of(driver).username {
            Some(_) => Self::read_text(&self.username_editor, cx),
            None => String::new(),
        };
        let password = Self::read_text(&self.password_editor, cx);
        let database_raw = match FieldLabels::of(driver).database {
            Some(_) => Self::read_text(&self.database_editor, cx),
            None => String::new(),
        };

        // A host is the one thing a connection cannot be made without. Servers
        // reached with no credentials at all are ordinary -- a local instance
        // with trust authentication, a read-only replica open to the network --
        // and every provider already leaves the credentials out of the URI when
        // there is no user to put in it.
        if host.is_empty() {
            return None;
        }
        let port: u16 = port_str.parse().unwrap_or_else(|_| driver.default_port());

        Some(ConnectionConfig {
            id: Uuid::new_v4(),
            label: if label_raw.is_empty() {
                match username.is_empty() {
                    true => host.clone(),
                    false => format!("{}@{}", username, host),
                }
            } else {
                label_raw
            },
            driver,
            host,
            port,
            username,
            password,
            database: if database_raw.is_empty() {
                None
            } else {
                Some(database_raw)
            },
            auto_connect: self.auto_connect,
            ssh_host,
            ssh_port,
            ssh_username,
            ssh_private_key_path,
            ssh_auth_method,
            ssh_password,
            ssl_mode,
            ssl_ca_path,
            ssl_client_cert_path,
            ssl_client_key_path,
            k8s_context,
            k8s_namespace,
            k8s_kubeconfig_path,
            k8s_tunnel_mode,
            k8s_relay_command,
            k8s_target_kind,
            k8s_target_name,
            folder,
            folder_id: None,
            order: 0,
            env_color,
            read_only: self.read_only,
            deprecated: self.deprecated,
            transaction_idle_minutes: self.transaction_idle_minutes,
            row_stall_seconds: self.row_stall_seconds(cx),
            warehouse,
            role,
            credentials_path,
            billing_project,
            billing_cap_gibibytes,
            sasl_mechanism,
        })
    }

    fn render_chip(
        label: &'static str,
        is_selected: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &gpui::ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        div()
            .id(SharedString::from(format!("chip-{label}")))
            .debug_selector(move || format!("chip-{label}"))
            .px_2()
            .py_0p5()
            .rounded_md()
            .cursor_pointer()
            .when(is_selected, |el| el.bg(colors.element_selected))
            .when(!is_selected, |el| {
                el.hover(|el| el.bg(colors.element_hover))
            })
            .child(
                Label::new(label)
                    .size(LabelSize::Small)
                    .color(if is_selected {
                        Color::Default
                    } else {
                        Color::Muted
                    }),
            )
            .on_click(cx.listener(on_click))
    }

    fn render_field(
        label: &'static str,
        editor: Entity<Editor>,
        border: gpui::Hsla,
        field_bg: gpui::Hsla,
    ) -> impl IntoElement {
        div()
            .debug_selector(move || format!("field-{label}"))
            .flex()
            .flex_col()
            .gap_1()
            .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .min_h(px(34.))
                    .px_2()
                    .py_1p5()
                    .rounded_lg()
                    .border_1()
                    .border_color(border)
                    .bg(field_bg)
                    .child(editor),
            )
    }

    fn render_driver_row(
        driver: DatabaseDriver,
        selected: DatabaseDriver,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let label = SharedString::from(driver.to_string());
        let is_selected = driver == selected;
        let colors = cx.theme().colors();
        h_flex()
            .id(SharedString::from(format!("driver-row-{label}")))
            .debug_selector({
                let label = label.clone();
                move || format!("driver-row-{label}")
            })
            .w_full()
            .gap_2()
            .px_2()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .when(is_selected, |row| row.bg(colors.element_selected))
            .when(!is_selected, |row| {
                row.hover(|row| row.bg(colors.element_hover))
            })
            .child(brand_icon(driver, IconSize::Small))
            .child(Label::new(label).color(if is_selected {
                Color::Default
            } else {
                Color::Muted
            }))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.set_driver(driver, window, cx);
            }))
            .into_any_element()
    }
}

impl EventEmitter<DismissEvent> for ConnectionView {}

impl Focusable for ConnectionView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for ConnectionView {
    type Event = DismissEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.title.clone()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Plus))
    }

    fn to_item_events(_event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(ItemEvent::CloseItem);
    }
}

impl ConnectionView {
    /// The window's own footer: what a dialog puts at the bottom, outside the
    /// form, so the buttons stay where the reader looks for them however far the
    /// form has been scrolled.
    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let how_the_test_went = match &self.test_state {
            TestState::Idle => None,
            TestState::Testing => Some(("Testing…".to_string(), Color::Muted)),
            TestState::Success => Some(("Connected".to_string(), Color::Success)),
            TestState::Failure(message) => Some((message.clone(), Color::Error)),
        };

        h_flex()
            .id("connection-view-footer")
            .debug_selector(|| "connection-view-footer".to_string())
            .flex_none()
            .w_full()
            .px_6()
            .py_3()
            .gap_3()
            .items_center()
            .justify_between()
            .border_t_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .child(
                h_flex()
                    .items_center()
                    .gap_3()
                    .debug_selector(|| "connection-view-footer-left".to_string())
                    // Half the bar at most, and what does not fit is cut short:
                    // asking a flex row to give way is not enough here, because
                    // the text in it reports its whole width as the least it can
                    // take. A button pushed past the edge of the window cannot be
                    // clicked at all, so the labels are what lose the argument.
                    .max_w(gpui::relative(0.5))
                    .min_w_0()
                    .flex_shrink(1.)
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .flex_shrink(1.)
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_none()
                                    .debug_selector(|| "auto-connect-checkbox".to_string())
                                    .child(
                                        Checkbox::new(
                                            "auto-connect",
                                            match self.auto_connect {
                                                true => ToggleState::Selected,
                                                false => ToggleState::Unselected,
                                            },
                                        )
                                        .on_click(
                                            cx.listener(|this, _state, _, cx| {
                                                this.auto_connect = !this.auto_connect;
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            )
                            // The label is what gives way, so it needs room to
                            // give: a text element reports its whole width as its
                            // smallest unless something around it says otherwise.
                            .child(
                                div().min_w_0().overflow_hidden().child(
                                    Label::new("Auto-connect on startup")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                ),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .flex_shrink(1.)
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_none()
                                    .debug_selector(|| "read-only-checkbox".to_string())
                                    .child(
                                        Checkbox::new(
                                            "read-only",
                                            match self.read_only {
                                                true => ToggleState::Selected,
                                                false => ToggleState::Unselected,
                                            },
                                        )
                                        .on_click(
                                            cx.listener(|this, _state, _, cx| {
                                                this.read_only = !this.read_only;
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            )
                            // The label is what gives way, so it needs room to
                            // give: a text element reports its whole width as its
                            // smallest unless something around it says otherwise.
                            .child(
                                div().min_w_0().overflow_hidden().child(
                                    Label::new("Read-only (block all writes)")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .debug_selector(|| "deprecated-checkbox".to_string())
                                    .child(
                                        Checkbox::new(
                                            "deprecated",
                                            match self.deprecated {
                                                true => ToggleState::Selected,
                                                false => ToggleState::Unselected,
                                            },
                                        )
                                        .on_click(
                                            cx.listener(|this, _state, _, cx| {
                                                this.deprecated = !this.deprecated;
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                div().min_w_0().overflow_hidden().child(
                                    Label::new("Deprecated")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                ),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    // Shrinkable as a whole so a long failure gives way, with
                    // the buttons held at their own width inside it: a button
                    // pushed past the edge of the window cannot be clicked.
                    .min_w_0()
                    .flex_shrink(1.)
                    .when_some(how_the_test_went, |el, (message, color)| {
                        el.child(
                            div()
                                .min_w_0()
                                .flex_shrink(1.)
                                .overflow_hidden()
                                .debug_selector(|| "test-connection-message".to_string())
                                .child(
                                    Label::new(message)
                                        .size(LabelSize::Small)
                                        .color(color)
                                        .truncate(),
                                ),
                        )
                    })
                    // Each button carries its own weight: what is tried, what is
                    // given up on, and what is kept read as three different
                    // things, and the one the reader is most likely to want is
                    // the one that stands out.
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_none()
                            .child(
                                div()
                                    .debug_selector(|| "test-connection-button".to_string())
                                    .child(
                                        // Not disabled while a test is running:
                                        // the message beside it already says so,
                                        // and a test against a host that says
                                        // nothing at all is at the mercy of the
                                        // operating system's own patience -- a
                                        // button disabled for two minutes reads
                                        // as a broken one.
                                        Button::new("test", "Test Connection")
                                            .style(ButtonStyle::Tinted(ui::TintColor::Success))
                                            .size(ButtonSize::Large)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.run_test_connection(cx);
                                            })),
                                    ),
                            )
                            .child(
                                div().debug_selector(|| "cancel-button".to_string()).child(
                                    Button::new("cancel", "Cancel")
                                        .style(cyberpunk::Rank::Neutral.style())
                                        .size(ButtonSize::Large)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close(window, cx);
                                        })),
                                ),
                            )
                            .child(
                                // Saving is all this does: the connection is
                                // written down and the window closes. Nothing is
                                // dialled until the reader opens it.
                                div().debug_selector(|| "save-button".to_string()).child(
                                    Button::new("save", "Save")
                                        .style(cyberpunk::Rank::Accent.style())
                                        .size(ButtonSize::Large)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            if let Some(config) = this.build_config(cx) {
                                                if let Some(callback) = this.on_confirm.take() {
                                                    callback(config, cx);
                                                }
                                            }
                                            this.close(window, cx);
                                        })),
                                ),
                            ),
                    ),
            )
    }
}

impl Render for ConnectionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_file_based = self.selected_driver.is_file_based();
        let labels = FieldLabels::of(self.selected_driver);
        let selected_driver = self.selected_driver;
        let use_ssh = self.use_ssh;
        let use_kubernetes_tunnel = self.use_kubernetes_tunnel;
        let k8s_tunnel_mode = self.k8s_tunnel_mode;
        let k8s_relay_command = self.k8s_relay_command;
        let k8s_target_kind = self.k8s_target_kind;

        let colors = cx.theme().colors();
        let page_bg = colors.editor_background;
        let card_bg = colors.elevated_surface_background;
        let field_border = colors.border;
        let field_bg = colors.background;
        let divider = colors.border_variant;

        let filter = Self::read_text(&self.driver_filter_editor, cx);
        let drivers = drivers_matching(&filter);
        let sidebar = v_flex()
            .w(px(220.))
            .h_full()
            .flex_none()
            .border_r_1()
            .border_color(divider)
            .child(
                div().flex_none().px_3().pt_3().pb_1().child(
                    h_flex()
                        .debug_selector(|| "driver-filter".to_string())
                        .w_full()
                        .gap_1p5()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(field_border)
                        .bg(field_bg)
                        .child(
                            Icon::new(IconName::MagnifyingGlass)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(self.driver_filter_editor.clone()),
                        ),
                ),
            )
            .child(
                div()
                    .debug_selector(|| "driver-list".to_string())
                    .relative()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .id("driver-list")
                            .size_full()
                            .gap_0p5()
                            .px_3()
                            .pb_3()
                            .overflow_y_scroll()
                            .track_scroll(&self.driver_list_scroll)
                            .when(drivers.is_empty(), |list| {
                                list.child(
                                    Label::new("No such database")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            })
                            .children(drivers.into_iter().map(|driver| {
                                Self::render_driver_row(driver, selected_driver, cx)
                            })),
                    )
                    .custom_scrollbars(
                        Scrollbars::always_visible(ScrollAxes::Vertical)
                            .id("driver-list-scrollbar")
                            .tracked_scroll_handle(&self.driver_list_scroll),
                        window,
                        cx,
                    ),
            );

        let header = h_flex()
            .gap_2()
            .items_center()
            .child(brand_icon(selected_driver, IconSize::Medium))
            .child(
                Label::new(format!("{} — {}", self.title, selected_driver)).size(LabelSize::Large),
            );

        let fields = v_flex()
            .w_full()
            .flex_none()
            .gap_3()
            .p_4()
            .child(header)
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Self::render_field(
                        "Name",
                        self.label_editor.clone(),
                        field_border,
                        field_bg,
                    )))
                    .child(div().flex_1().child(Self::render_field(
                        "Folder",
                        self.folder_editor.clone(),
                        field_border,
                        field_bg,
                    ))),
            )
            .child({
                let color_raw = Self::read_text(&self.color_editor, cx);
                let current_norm = parse_hex_color(color_raw.trim()).map(|_| {
                    format!(
                        "#{}",
                        color_raw.trim().trim_start_matches('#').to_lowercase()
                    )
                });
                let swatch_color = parse_hex_color(color_raw.trim())
                    .map(|(r, g, b)| gpui::rgb(rgb_to_u32(r, g, b)));
                let accent = cx.theme().colors().text_accent;

                let mut presets = h_flex().gap_3().flex_wrap();
                for (name, hex) in ENV_COLOR_PRESETS {
                    let hex = *hex;
                    let is_selected = current_norm.as_deref() == Some(hex);
                    let dot_color =
                        parse_hex_color(hex).map(|(r, g, b)| gpui::rgb(rgb_to_u32(r, g, b)));
                    presets = presets.child(
                        h_flex()
                            .id(SharedString::from(format!("env-preset-{name}")))
                            .debug_selector(move || format!("env-preset-{name}"))
                            .gap_1p5()
                            .items_center()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.color_editor.update(cx, |editor, cx| {
                                    editor.set_text(hex, window, cx);
                                });
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .size(px(16.))
                                    .rounded_full()
                                    .border_2()
                                    .border_color(if is_selected { accent } else { field_border })
                                    .when_some(dot_color, |el, color| el.bg(color)),
                            )
                            .child(Label::new(SharedString::from(*name)).size(LabelSize::Small)),
                    );
                }
                presets = presets.child(
                    div()
                        .debug_selector(|| "env-preset-none".to_string())
                        .child(
                            Button::new("env-preset-none", "No Color")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.color_editor.update(cx, |editor, cx| {
                                        editor.set_text("", window, cx);
                                    });
                                    cx.notify();
                                })),
                        ),
                );

                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_end()
                            .child(div().flex_1().child(Self::render_field(
                                "Environment Color",
                                self.color_editor.clone(),
                                field_border,
                                field_bg,
                            )))
                            .child(
                                div()
                                    .w(px(24.))
                                    .h(px(24.))
                                    .mb(px(2.))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(field_border)
                                    .when_some(swatch_color, |el, color| el.bg(color))
                                    .when(swatch_color.is_none(), |el| el.bg(field_bg)),
                            ),
                    )
                    .child(presets)
            })
            .child(if is_file_based {
                div().w_full().child(Self::render_field(
                    labels.host,
                    self.host_editor.clone(),
                    field_border,
                    field_bg,
                ))
            } else {
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Self::render_field(
                        labels.host,
                        self.host_editor.clone(),
                        field_border,
                        field_bg,
                    )))
                    .child(div().w(px(120.)).child(Self::render_field(
                        "Port",
                        self.port_editor.clone(),
                        field_border,
                        field_bg,
                    )))
            })
            .when(!is_file_based, |el| {
                el.child(
                    h_flex()
                        .gap_2()
                        .when_some(labels.username, |el, label| {
                            el.child(div().flex_1().child(Self::render_field(
                                label,
                                self.username_editor.clone(),
                                field_border,
                                field_bg,
                            )))
                        })
                        .child(div().flex_1().child(Self::render_field(
                            labels.password,
                            self.password_editor.clone(),
                            field_border,
                            field_bg,
                        ))),
                )
                .when_some(labels.database, |el, label| {
                    el.child(Self::render_field(
                        label,
                        self.database_editor.clone(),
                        field_border,
                        field_bg,
                    ))
                })
                .when(selected_driver == DatabaseDriver::Kafka, |el| {
                    let chosen = self.sasl_mechanism;
                    let mut row = h_flex().items_center().gap_2().child(
                        Label::new("SASL Mechanism")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    );
                    for mechanism in [
                        SaslMechanism::None,
                        SaslMechanism::Plain,
                        SaslMechanism::ScramSha256,
                        SaslMechanism::ScramSha512,
                    ] {
                        row = row.child(Self::render_chip(
                            mechanism.name().unwrap_or("No SASL"),
                            chosen == mechanism,
                            cx,
                            move |this, _, _, cx| {
                                this.sasl_mechanism = mechanism;
                                cx.notify();
                            },
                        ));
                    }
                    el.child(row)
                })
                .when_some(labels.credentials_path, |el, label| {
                    el.child(Self::render_field(
                        label,
                        self.credentials_path_editor.clone(),
                        field_border,
                        field_bg,
                    ))
                })
                .when(selected_driver == DatabaseDriver::Snowflake, |el| {
                    el.child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Self::render_field(
                                "Warehouse",
                                self.warehouse_editor.clone(),
                                field_border,
                                field_bg,
                            )))
                            .child(div().flex_1().child(Self::render_field(
                                "Role",
                                self.role_editor.clone(),
                                field_border,
                                field_bg,
                            ))),
                    )
                })
                .when(selected_driver == DatabaseDriver::BigQuery, |el| {
                    el.child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Self::render_field(
                                "Billing Project",
                                self.billing_project_editor.clone(),
                                field_border,
                                field_bg,
                            )))
                            .child(div().flex_1().child(Self::render_field(
                                "Billing Cap per Query, GiB (0 for none)",
                                self.billing_cap_editor.clone(),
                                field_border,
                                field_bg,
                            ))),
                    )
                })
                .when(selected_driver.supports_ssl_mode(), |el| {
                        el.child(
                            v_flex()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Label::new("SSL Mode")
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        )
                                        .child(Self::render_chip(
                                            "Disabled",
                                            self.ssl_mode == SslMode::Disabled,
                                            cx,
                                            |this, _, _, cx| {
                                                this.ssl_mode_chosen = true;
                                                this.ssl_mode = SslMode::Disabled;
                                                cx.notify();
                                            },
                                        ))
                                        .child(Self::render_chip(
                                            "Require",
                                            self.ssl_mode == SslMode::Require,
                                            cx,
                                            |this, _, _, cx| {
                                                this.ssl_mode_chosen = true;
                                                this.ssl_mode = SslMode::Require;
                                                cx.notify();
                                            },
                                        ))
                                        .child(Self::render_chip(
                                            "Verify CA",
                                            self.ssl_mode == SslMode::VerifyCa,
                                            cx,
                                            |this, _, _, cx| {
                                                this.ssl_mode_chosen = true;
                                                this.ssl_mode = SslMode::VerifyCa;
                                                cx.notify();
                                            },
                                        ))
                                        .child(Self::render_chip(
                                            "Verify Full",
                                            self.ssl_mode == SslMode::VerifyFull,
                                            cx,
                                            |this, _, _, cx| {
                                                this.ssl_mode_chosen = true;
                                                this.ssl_mode = SslMode::VerifyFull;
                                                cx.notify();
                                            },
                                        )),
                                )
                                .when(
                                    matches!(
                                        self.ssl_mode,
                                        SslMode::VerifyCa | SslMode::VerifyFull
                                    ),
                                    |el| {
                                        el.child(Self::render_field(
                                            "CA Certificate Path",
                                            self.ssl_ca_path_editor.clone(),
                                            field_border,
                                            field_bg,
                                        ))
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .child(div().flex_1().child(Self::render_field(
                                                    "Client Certificate Path",
                                                    self.ssl_client_cert_path_editor.clone(),
                                                    field_border,
                                                    field_bg,
                                                )))
                                                .child(div().flex_1().child(Self::render_field(
                                                    "Client Key Path",
                                                    self.ssl_client_key_path_editor.clone(),
                                                    field_border,
                                                    field_bg,
                                                ))),
                                        )
                                    },
                                ),
                        )
                    },
                )
            })
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .debug_selector(|| "use-ssh-checkbox".to_string())
                            .child(
                                Checkbox::new(
                                    "use-ssh",
                                    if use_ssh {
                                        ToggleState::Selected
                                    } else {
                                        ToggleState::Unselected
                                    },
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.use_ssh = !this.use_ssh;
                                    cx.notify();
                                })),
                            ),
                    )
                    .child(Label::new("SSH Tunnel").size(LabelSize::Small)),
            )
            .when(use_ssh, |el| {
                el.child(
                    v_flex()
                        .gap_2()
                        .pl_3()
                        .border_l_2()
                        .border_color(divider)
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(Self::render_field(
                                    "SSH Host",
                                    self.ssh_host_editor.clone(),
                                    field_border,
                                    field_bg,
                                )))
                                .child(div().w(px(96.)).child(Self::render_field(
                                    "Port",
                                    self.ssh_port_editor.clone(),
                                    field_border,
                                    field_bg,
                                ))),
                        )
                        .child(Self::render_field(
                            "SSH Username",
                            self.ssh_username_editor.clone(),
                            field_border,
                            field_bg,
                        ))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(Self::render_chip(
                                    "Key File",
                                    self.ssh_auth_method == SshAuthMethod::KeyFile,
                                    cx,
                                    |this, _, _, cx| {
                                        this.ssh_auth_method = SshAuthMethod::KeyFile;
                                        cx.notify();
                                    },
                                ))
                                .child(Self::render_chip(
                                    "Password",
                                    self.ssh_auth_method == SshAuthMethod::Password,
                                    cx,
                                    |this, _, _, cx| {
                                        this.ssh_auth_method = SshAuthMethod::Password;
                                        cx.notify();
                                    },
                                )),
                        )
                        .child(if self.ssh_auth_method == SshAuthMethod::KeyFile {
                            Self::render_field(
                                "Private Key Path",
                                self.ssh_key_path_editor.clone(),
                                field_border,
                                field_bg,
                            )
                        } else {
                            Self::render_field(
                                "SSH Password",
                                self.ssh_password_editor.clone(),
                                field_border,
                                field_bg,
                            )
                        }),
                )
            })
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .debug_selector(|| "use-kubernetes-tunnel-checkbox".to_string())
                            .child(
                                Checkbox::new(
                                    "use-kubernetes-tunnel",
                                    if use_kubernetes_tunnel {
                                        ToggleState::Selected
                                    } else {
                                        ToggleState::Unselected
                                    },
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.use_kubernetes_tunnel = !this.use_kubernetes_tunnel;
                                    cx.notify();
                                })),
                            ),
                    )
                    .child(Label::new("Kubernetes Tunnel").size(LabelSize::Small)),
            )
            .when(use_kubernetes_tunnel, |el| {
                el.child(
                    v_flex()
                        .gap_2()
                        .pl_3()
                        .border_l_2()
                        .border_color(divider)
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(Self::render_field(
                                    "Kubeconfig Context",
                                    self.k8s_context_editor.clone(),
                                    field_border,
                                    field_bg,
                                )))
                                .child(div().flex_1().child(Self::render_field(
                                    "Namespace",
                                    self.k8s_namespace_editor.clone(),
                                    field_border,
                                    field_bg,
                                ))),
                        )
                        .child(Self::render_field(
                            "Kubeconfig Path (optional)",
                            self.k8s_kubeconfig_path_editor.clone(),
                            field_border,
                            field_bg,
                        ))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(Self::render_chip(
                                    "Pod",
                                    k8s_target_kind == KubernetesTargetKind::Pod,
                                    cx,
                                    |this, _, _, cx| {
                                        this.k8s_target_kind = KubernetesTargetKind::Pod;
                                        cx.notify();
                                    },
                                ))
                                .child(Self::render_chip(
                                    "Service",
                                    k8s_target_kind == KubernetesTargetKind::Service,
                                    cx,
                                    |this, _, _, cx| {
                                        this.k8s_target_kind = KubernetesTargetKind::Service;
                                        cx.notify();
                                    },
                                )),
                        )
                        .child(Self::render_field(
                            if k8s_target_kind == KubernetesTargetKind::Pod {
                                "Pod name"
                            } else {
                                "Service name"
                            },
                            self.k8s_target_name_editor.clone(),
                            field_border,
                            field_bg,
                        ))
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    Label::new("Tunnel mode")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(Self::render_chip(
                                            "Port-forward",
                                            k8s_tunnel_mode == KubernetesTunnelModeKind::PortForward,
                                            cx,
                                            |this, _, _, cx| {
                                                this.k8s_tunnel_mode =
                                                    KubernetesTunnelModeKind::PortForward;
                                                cx.notify();
                                            },
                                        ))
                                        .child(Self::render_chip(
                                            "Exec (kubectl exec)",
                                            k8s_tunnel_mode == KubernetesTunnelModeKind::Exec,
                                            cx,
                                            |this, _, _, cx| {
                                                this.k8s_tunnel_mode =
                                                    KubernetesTunnelModeKind::Exec;
                                                cx.notify();
                                            },
                                        )),
                                )
                                .child(
                                    Label::new(match k8s_tunnel_mode {
                                        KubernetesTunnelModeKind::PortForward => {
                                            "Requires the 'portforward' RBAC permission on the target pod or service."
                                        }
                                        KubernetesTunnelModeKind::Exec => {
                                            "Requires the 'exec' RBAC permission. Bridges the connection through a relay binary already present in the container."
                                        }
                                    })
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                                ),
                        )
                        .when(k8s_tunnel_mode == KubernetesTunnelModeKind::Exec, |el| {
                            el.child(
                                h_flex()
                                    .gap_2()
                                    .child(Self::render_chip(
                                        "socat",
                                        k8s_relay_command == KubernetesRelayCommandKind::Socat,
                                        cx,
                                        |this, _, _, cx| {
                                            this.k8s_relay_command =
                                                KubernetesRelayCommandKind::Socat;
                                            cx.notify();
                                        },
                                    ))
                                    .child(Self::render_chip(
                                        "nc",
                                        k8s_relay_command == KubernetesRelayCommandKind::Nc,
                                        cx,
                                        |this, _, _, cx| {
                                            this.k8s_relay_command = KubernetesRelayCommandKind::Nc;
                                            cx.notify();
                                        },
                                    )),
                            )
                        })
                        .when_some(kubernetes_tunnel_caveat(selected_driver), |el, caveat| {
                            el.child(
                                div()
                                    .debug_selector(|| "k8s-tunnel-caveat".to_string())
                                    .p_2()
                                    .rounded_md()
                                    .bg(page_bg)
                                    .border_1()
                                    .border_color(divider)
                                    .child(
                                        Label::new(caveat)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    ),
                            )
                        }),
                )
            });

        // No frame around the body. The window is already a frame; a second one
        // inside it reads as a window within a window, and the space between the
        // two borders is spent saying nothing. The list and the form are told
        // apart by the divider between them, which is what a divider is for.
        // Each side scrolls by itself: the list is longer than most windows, and
        // the form must not leave with the row that was picked at its end.
        let form = div()
            .relative()
            .h_full()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .id("connection-form")
                    .debug_selector(|| "connection-form".to_string())
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.form_scroll)
                    .child(fields),
            )
            .custom_scrollbars(
                Scrollbars::always_visible(ScrollAxes::Vertical)
                    .id("connection-form-scrollbar")
                    .tracked_scroll_handle(&self.form_scroll),
                window,
                cx,
            );
        let card = h_flex()
            .size_full()
            .items_stretch()
            .bg(card_bg)
            .child(sidebar)
            .child(form);

        let body = div()
            .id("connection-view")
            .debug_selector(|| "connection-view".to_string())
            .track_focus(&self.focus_handle)
            .key_context("ConnectionView")
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.close(window, cx)))
            .bg(page_bg)
            .overflow_hidden()
            .child(card);

        // A window of its own gets a window's shell: a bar to drag it by and
        // borders to pull. The same view can also be put in a pane as a tab,
        // which has both already and must not grow a second set.
        // A footer belongs to whatever holds the form, window or tab alike: it
        // is outside the scrolling so the buttons never scroll away.
        if window.window_handle().downcast::<Self>().is_none() {
            return v_flex()
                .size_full()
                .bg(page_bg)
                .child(body.flex_1().min_h_0().w_full())
                .child(self.render_footer(cx))
                .into_any_element();
        }

        client_side_decorations(
            v_flex()
                .size_full()
                .bg(page_bg)
                .child(
                    div()
                        .debug_selector(|| "connection-view-titlebar".to_string())
                        .w_full()
                        .flex_none()
                        .children(self.title_bar.clone()),
                )
                .child(body.flex_1().min_h_0().w_full())
                .child(self.render_footer(cx)),
            window,
            cx,
        )
        .into_any_element()
    }
}

const DRIVER_FILTER_PLACEHOLDER: &str = "Find a database…";

/// Other names people look for a database by.
fn other_names(driver: DatabaseDriver) -> &'static str {
    match driver {
        DatabaseDriver::PostgreSQL => "pg psql",
        DatabaseDriver::SqlServer => "mssql azure microsoft",
        DatabaseDriver::MongoDB => "documentdb atlas",
        DatabaseDriver::Cassandra => "scylladb cql",
        DatabaseDriver::Redshift => "aws",
        DatabaseDriver::DynamoDb => "aws",
        DatabaseDriver::BigQuery => "google gcp",
        DatabaseDriver::Trino => "presto starburst",
        DatabaseDriver::SingleStore => "memsql",
        DatabaseDriver::Kafka => "redpanda",
        DatabaseDriver::DuckDb => "parquet csv json",
        _ => "",
    }
}

/// The databases whose name holds what was typed, whatever its case and spaces, or
/// else those that go by another name beginning with it.
fn drivers_matching(typed: &str) -> Vec<DatabaseDriver> {
    let plain = |text: &str| -> String {
        text.chars()
            .filter(|character| character.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let typed = plain(typed);
    DRIVERS_IN_THE_LIST
        .into_iter()
        .filter(|driver| {
            plain(&driver.to_string()).contains(&typed)
                || other_names(*driver)
                    .split_whitespace()
                    .any(|name| name.starts_with(&typed))
        })
        .collect()
}

/// A list that opens with the database of the connection in sight.
fn scrolled_to(driver: DatabaseDriver) -> ScrollHandle {
    let scroll = ScrollHandle::new();
    if let Some(row) = DRIVERS_IN_THE_LIST
        .iter()
        .position(|listed| *listed == driver)
    {
        scroll.scroll_to_item(row);
    }
    scroll
}

/// In the order the list has always had, and then the newer ones by family.
const DRIVERS_IN_THE_LIST: [DatabaseDriver; DatabaseDriver::ALL.len()] = [
    DatabaseDriver::MySQL,
    DatabaseDriver::PostgreSQL,
    DatabaseDriver::MongoDB,
    DatabaseDriver::Cassandra,
    DatabaseDriver::SQLite,
    DatabaseDriver::Aerospike,
    DatabaseDriver::Redis,
    DatabaseDriver::ClickHouse,
    DatabaseDriver::MariaDb,
    DatabaseDriver::SqlServer,
    DatabaseDriver::CockroachDb,
    DatabaseDriver::Elasticsearch,
    DatabaseDriver::OpenSearch,
    DatabaseDriver::Neo4j,
    DatabaseDriver::Trino,
    DatabaseDriver::DynamoDb,
    DatabaseDriver::InfluxDb,
    DatabaseDriver::Snowflake,
    DatabaseDriver::BigQuery,
    DatabaseDriver::Oracle,
    DatabaseDriver::SapHana,
    DatabaseDriver::DuckDb,
    DatabaseDriver::Databricks,
    DatabaseDriver::Redshift,
    DatabaseDriver::TimescaleDb,
    DatabaseDriver::YugabyteDb,
    DatabaseDriver::Greenplum,
    DatabaseDriver::QuestDb,
    DatabaseDriver::TiDb,
    DatabaseDriver::SingleStore,
    DatabaseDriver::StarRocks,
    DatabaseDriver::Doris,
    DatabaseDriver::Valkey,
    DatabaseDriver::Kafka,
    DatabaseDriver::Couchbase,
    DatabaseDriver::SurrealDb,
    DatabaseDriver::Etcd,
];

/// The user a new connection starts with: the one that a server is installed with, or
/// none where the field holds something else or is mostly left empty.
fn default_username(driver: DatabaseDriver) -> &'static str {
    match driver {
        DatabaseDriver::Databricks
        | DatabaseDriver::Kafka
        | DatabaseDriver::Etcd
        | DatabaseDriver::Valkey
        | DatabaseDriver::Oracle
        | DatabaseDriver::SapHana
        | DatabaseDriver::Redshift => "",
        DatabaseDriver::QuestDb => "admin",
        DatabaseDriver::Couchbase => "Administrator",
        DatabaseDriver::TimescaleDb => "postgres",
        DatabaseDriver::YugabyteDb => "yugabyte",
        DatabaseDriver::Greenplum => "gpadmin",
        _ => "root",
    }
}

const WAREHOUSE_PLACEHOLDER: &str = "The user's default";
const ROLE_PLACEHOLDER: &str = "The user's default";
const CREDENTIALS_PLACEHOLDER: &str = "Path (optional)";
const BILLING_PROJECT_PLACEHOLDER: &str = "The same project";

/// What the fields that every server has are called for one kind of it, and `None`
/// for one that it has no use for.
struct FieldLabels {
    host: &'static str,
    username: Option<&'static str>,
    password: &'static str,
    database: Option<&'static str>,
    credentials_path: Option<&'static str>,
}

impl Default for FieldLabels {
    fn default() -> Self {
        Self {
            host: "Host",
            username: Some("Username"),
            password: "Password",
            database: Some("Database"),
            credentials_path: None,
        }
    }
}

impl FieldLabels {
    fn of(driver: DatabaseDriver) -> Self {
        match driver {
            DatabaseDriver::DynamoDb => Self {
                username: Some("Access Key ID"),
                password: "Secret Access Key",
                database: Some("Region"),
                ..Self::default()
            },
            DatabaseDriver::InfluxDb => Self {
                username: Some("Username (empty with a token)"),
                password: "Password or Token",
                ..Self::default()
            },
            DatabaseDriver::Trino => Self {
                database: Some("Catalog or Catalog.Schema"),
                ..Self::default()
            },
            DatabaseDriver::Snowflake => Self {
                host: "Account (organization-account)",
                password: "Access Token, or Passphrase of the Key",
                database: Some("Database or Database.Schema"),
                credentials_path: Some("Private Key File"),
                ..Self::default()
            },
            DatabaseDriver::BigQuery => Self {
                username: None,
                password: "Service Account Key (JSON), if not in a file",
                database: Some("Project or Project.Dataset"),
                credentials_path: Some(
                    "Service Account Key or Application Default Credentials File",
                ),
                ..Self::default()
            },
            DatabaseDriver::SQLite => Self {
                host: "File Path",
                ..Self::default()
            },
            DatabaseDriver::DuckDb => Self {
                host: "File Path (empty for a database in memory)",
                ..Self::default()
            },
            DatabaseDriver::Kafka => Self {
                host: "Bootstrap Servers (separated by commas)",
                database: None,
                ..Self::default()
            },
            DatabaseDriver::Etcd => Self {
                host: "Endpoints (separated by commas)",
                database: None,
                ..Self::default()
            },
            DatabaseDriver::SurrealDb => Self {
                database: Some("Namespace/Database"),
                ..Self::default()
            },
            DatabaseDriver::Couchbase => Self {
                database: Some("Bucket or Bucket.Scope"),
                ..Self::default()
            },
            DatabaseDriver::Databricks => Self {
                username: Some("Warehouse ID or HTTP Path"),
                password: "Access Token, or Client ID:Secret",
                database: Some("Catalog or Catalog.Schema"),
                ..Self::default()
            },
            DatabaseDriver::Oracle => Self {
                database: Some("Service Name, or :SID"),
                ..Self::default()
            },
            DatabaseDriver::SapHana => Self {
                database: Some("Tenant Database"),
                ..Self::default()
            },
            DatabaseDriver::Valkey => Self {
                database: Some("Database Number"),
                ..Self::default()
            },
            _ => Self::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::{FakeFs, Project};
    use settings::SettingsStore;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            // The form opens a window of its own, and a window is given the
            // application's own id.
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
    }

    /// A whole editor window, which is what the panel asks the form for.
    async fn an_editor_window(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        gpui::AnyWindowHandle,
        gpui::VisualTestContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let editor = cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let workspace = editor.root(cx).expect("the editor window has a workspace");
        let handle: gpui::AnyWindowHandle = editor.into();
        let editor_cx = gpui::VisualTestContext::from_window(handle, cx);
        editor_cx.run_until_parked();
        (workspace, handle, editor_cx)
    }

    /// Asks for the form the way the panel does, and hands back the window it
    /// opened.
    fn open_the_form(
        workspace: &Entity<Workspace>,
        editing: Option<ConnectionConfig>,
        editor_cx: &mut gpui::VisualTestContext,
    ) -> gpui::WindowHandle<ConnectionView> {
        let asked_by = workspace.downgrade();
        editor_cx.update(|_, cx| {
            open_window(
                asked_by,
                editing,
                cx,
                |_config: ConnectionConfig, _: &mut App| {},
            );
        });
        editor_cx.run_until_parked();
        editor_cx
            .update(|_, cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|window| window.downcast::<ConnectionView>())
            })
            .expect("the connection form opened a window of its own")
    }

    fn forms_open(cx: &mut gpui::VisualTestContext) -> usize {
        cx.update(|_, cx| {
            cx.windows()
                .into_iter()
                .filter(|window| window.downcast::<ConnectionView>().is_some())
                .count()
        })
    }

    #[test]
    fn env_color_presets_parse_to_valid_hex() {
        for (name, hex) in ENV_COLOR_PRESETS {
            assert!(
                parse_hex_color(hex).is_some(),
                "preset {name} has invalid hex {hex}"
            );
        }
    }

    #[gpui::test]
    async fn build_config_uses_selected_env_color_preset(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        let production_hex = ENV_COLOR_PRESETS
            .iter()
            .find(|(name, _)| *name == "Production")
            .map(|(_, hex)| *hex)
            .expect("Production preset exists");

        window
            .update(cx, |view, window, cx| {
                view.host_editor
                    .update(cx, |ed, cx| ed.set_text("db.example.com", window, cx));
                view.username_editor
                    .update(cx, |ed, cx| ed.set_text("alice", window, cx));
                // Picking a preset sets the color editor to its hex.
                view.color_editor
                    .update(cx, |ed, cx| ed.set_text(production_hex, window, cx));
            })
            .unwrap();

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build");
        assert_eq!(config.env_color.as_deref(), Some(production_hex));
    }

    #[gpui::test]
    async fn clicking_the_read_only_checkbox_toggles_it_in_the_built_config(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        window
            .update(cx, |view, window, cx| {
                view.host_editor
                    .update(cx, |ed, cx| ed.set_text("127.0.0.1", window, cx));
                view.username_editor
                    .update(cx, |ed, cx| ed.set_text("root", window, cx));
            })
            .unwrap();

        let default_config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build");
        assert!(
            !default_config.read_only,
            "a new connection must default to read-write"
        );

        let cx = &mut gpui::VisualTestContext::from_window(*window, cx);
        let checkbox = cx
            .debug_bounds("read-only-checkbox")
            .expect("the read-only checkbox should be rendered")
            .center();
        cx.simulate_click(checkbox, gpui::Modifiers::none());

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build");
        assert!(
            config.read_only,
            "a real click on the read-only checkbox must flip the built config's flag"
        );
    }

    #[gpui::test]
    async fn clicking_ssl_mode_and_ssh_auth_chips_updates_the_built_config(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        window
            .update(cx, |view, window, cx| {
                view.host_editor
                    .update(cx, |ed, cx| ed.set_text("db.example.com", window, cx));
                view.username_editor
                    .update(cx, |ed, cx| ed.set_text("root", window, cx));
                view.use_ssh = true;
                view.ssh_host_editor
                    .update(cx, |ed, cx| ed.set_text("bastion.example.com", window, cx));
                view.ssh_username_editor
                    .update(cx, |ed, cx| ed.set_text("tunneluser", window, cx));
            })
            .unwrap();

        let default_config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build");
        assert_eq!(
            default_config.ssl_mode,
            SslMode::Require,
            "a new MySQL connection starts with TLS required"
        );
        assert_eq!(default_config.ssh_auth_method, SshAuthMethod::KeyFile);

        let cx = &mut gpui::VisualTestContext::from_window(*window, cx);

        let disabled_chip = cx
            .debug_bounds("chip-Disabled")
            .expect("the SSL Disabled chip should be rendered for a MySQL connection")
            .center();
        cx.simulate_click(disabled_chip, gpui::Modifiers::none());

        let password_chip = cx
            .debug_bounds("chip-Password")
            .expect("the SSH auth-method Password chip should be rendered while SSH is enabled")
            .center();
        cx.simulate_click(password_chip, gpui::Modifiers::none());

        window
            .update(cx, |view, window, cx| {
                view.ssh_password_editor
                    .update(cx, |ed, cx| ed.set_text("tunnel-secret", window, cx));
            })
            .unwrap();

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build");
        assert_eq!(
            config.ssl_mode,
            SslMode::Disabled,
            "a real click on the Disabled chip must turn SSL off in the built config"
        );
        assert_eq!(
            config.ssh_auth_method,
            SshAuthMethod::Password,
            "a real click on the Password chip must switch the built config off key-file auth"
        );
        assert_eq!(config.ssh_password, "tunnel-secret");
    }

    /// Switching the driver moves an untouched SSL mode to the new driver's
    /// default, and leaves a mode the reader chose alone.
    #[gpui::test]
    async fn the_ssl_default_follows_the_driver_until_it_is_chosen(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));
        window
            .update(cx, |view, window, cx| {
                assert_eq!(view.ssl_mode, SslMode::Require, "MySQL starts with TLS");
                view.set_driver(DatabaseDriver::PostgreSQL, window, cx);
                assert_eq!(view.ssl_mode, SslMode::Disabled, "PostgreSQL does not");
                view.set_driver(DatabaseDriver::MySQL, window, cx);
                assert_eq!(view.ssl_mode, SslMode::Require);
                view.ssl_mode = SslMode::Require;
                view.ssl_mode_chosen = true;
                view.set_driver(DatabaseDriver::PostgreSQL, window, cx);
                assert_eq!(
                    view.ssl_mode,
                    SslMode::Require,
                    "a mode the reader chose stays, even when it is the old default"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn new_with_config_preserves_an_existing_read_only_flag(cx: &mut TestAppContext) {
        init_test(cx);
        let mut source = ConnectionConfig::default();
        source.host = "127.0.0.1".to_string();
        source.username = "root".to_string();
        source.read_only = true;

        let window =
            cx.add_window(|window, cx| ConnectionView::new_with_config(&source, window, cx));

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build");
        assert!(
            config.read_only,
            "editing an existing read-only connection must not silently clear the flag"
        );
    }

    #[gpui::test]
    async fn build_config_reads_network_fields(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        window
            .update(cx, |view, window, cx| {
                view.set_driver(DatabaseDriver::PostgreSQL, window, cx);
                view.label_editor
                    .update(cx, |ed, cx| ed.set_text("Prod", window, cx));
                view.host_editor
                    .update(cx, |ed, cx| ed.set_text("db.example.com", window, cx));
                view.port_editor
                    .update(cx, |ed, cx| ed.set_text("6543", window, cx));
                view.username_editor
                    .update(cx, |ed, cx| ed.set_text("alice", window, cx));
                view.password_editor
                    .update(cx, |ed, cx| ed.set_text("secret", window, cx));
                view.database_editor
                    .update(cx, |ed, cx| ed.set_text("shop", window, cx));
            })
            .unwrap();

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build when host and username are set");

        assert_eq!(config.driver, DatabaseDriver::PostgreSQL);
        assert_eq!(config.label, "Prod");
        assert_eq!(config.host, "db.example.com");
        assert_eq!(config.port, 6543);
        assert_eq!(config.username, "alice");
        assert_eq!(config.password, "secret");
        assert_eq!(config.database.as_deref(), Some("shop"));
        assert!(config.ssh_host.is_none());
    }

    /// A server reached with no credentials at all is ordinary: a local
    /// instance with trust authentication, a replica open to the network.
    /// Every provider already leaves the credentials out of the URI when there
    /// is no user to put in it, so the form has no reason to refuse one.
    #[gpui::test]
    async fn a_connection_needs_no_user_and_no_password(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        window
            .update(cx, |view, window, cx| {
                view.set_driver(DatabaseDriver::PostgreSQL, window, cx);
                view.host_editor
                    .update(cx, |ed, cx| ed.set_text("localhost", window, cx));
                // The form offers a user to start from; this is a reader
                // clearing it because the server asks for none.
                view.username_editor
                    .update(cx, |ed, cx| ed.set_text("", window, cx));
            })
            .unwrap();

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("a host on its own is enough to describe a connection");

        assert_eq!(config.host, "localhost");
        assert!(config.username.is_empty());
        assert!(config.password.is_empty());
        // Named after what it reaches, since there is no user to name it after.
        assert_eq!(config.label, "localhost");
    }

    #[gpui::test]
    async fn build_config_includes_ssh_fields_when_enabled(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        window
            .update(cx, |view, window, cx| {
                view.host_editor
                    .update(cx, |ed, cx| ed.set_text("127.0.0.1", window, cx));
                view.username_editor
                    .update(cx, |ed, cx| ed.set_text("root", window, cx));
                view.use_ssh = true;
                view.ssh_host_editor
                    .update(cx, |ed, cx| ed.set_text("bastion.example.com", window, cx));
                view.ssh_port_editor
                    .update(cx, |ed, cx| ed.set_text("2222", window, cx));
                view.ssh_username_editor
                    .update(cx, |ed, cx| ed.set_text("tunnel", window, cx));
                view.ssh_key_path_editor.update(cx, |ed, cx| {
                    ed.set_text("/home/u/.ssh/id_ed25519", window, cx)
                });
            })
            .unwrap();

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build");

        assert_eq!(config.ssh_host.as_deref(), Some("bastion.example.com"));
        assert_eq!(config.ssh_port, 2222);
        assert_eq!(config.ssh_username.as_deref(), Some("tunnel"));
        assert_eq!(
            config.ssh_private_key_path.as_deref(),
            Some("/home/u/.ssh/id_ed25519")
        );
    }

    #[gpui::test]
    async fn build_config_derives_label_for_file_based_driver(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        window
            .update(cx, |view, window, cx| {
                view.set_driver(DatabaseDriver::SQLite, window, cx);
                view.host_editor
                    .update(cx, |ed, cx| ed.set_text("/var/data/shop.db", window, cx));
            })
            .unwrap();

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build for a file path");

        assert_eq!(config.driver, DatabaseDriver::SQLite);
        assert_eq!(config.host, "/var/data/shop.db");
        assert_eq!(config.port, 0);
        assert_eq!(config.label, "shop.db");
    }

    #[gpui::test]
    async fn build_config_returns_none_without_host(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        window
            .update(cx, |view, window, cx| {
                view.host_editor
                    .update(cx, |ed, cx| ed.set_text("", window, cx));
                view.username_editor
                    .update(cx, |ed, cx| ed.set_text("root", window, cx));
            })
            .unwrap();

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap();
        assert!(config.is_none(), "missing host must fail validation");
    }

    #[gpui::test]
    async fn password_fields_render_masked(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        window
            .update(cx, |view, window, cx| {
                view.password_editor
                    .update(cx, |ed, cx| ed.set_text("s3cr3t-pw", window, cx));
                view.ssh_password_editor
                    .update(cx, |ed, cx| ed.set_text("ssh-s3cr3t", window, cx));
                view.username_editor
                    .update(cx, |ed, cx| ed.set_text("alice", window, cx));
            })
            .unwrap();

        window
            .update(cx, |view, window, cx| {
                // The rendered (display) text of a masked editor is bullets, not
                // the real characters; a plain-text field would echo them back.
                let password_display = view
                    .password_editor
                    .update(cx, |ed, cx| ed.snapshot(window, cx).display_snapshot.text());
                assert!(
                    !password_display.contains("s3cr3t-pw"),
                    "password field must not render its plaintext"
                );
                assert!(
                    password_display.chars().all(|c| c == '*'),
                    "password field must render as mask chars, got {password_display:?}"
                );

                let ssh_display = view
                    .ssh_password_editor
                    .update(cx, |ed, cx| ed.snapshot(window, cx).display_snapshot.text());
                assert!(
                    !ssh_display.contains("ssh-s3cr3t"),
                    "ssh password field must not render its plaintext"
                );
                assert!(
                    ssh_display.chars().all(|c| c == '*'),
                    "ssh password field must render as mask chars, got {ssh_display:?}"
                );

                // A non-secret field is unaffected: it still shows real text.
                let username_display = view
                    .username_editor
                    .update(cx, |ed, cx| ed.snapshot(window, cx).display_snapshot.text());
                assert_eq!(
                    username_display, "alice",
                    "non-secret fields must remain visible"
                );

                // The underlying value is preserved for building the config.
                let stored = ConnectionView::read_text(&view.password_editor, cx);
                assert_eq!(
                    stored, "s3cr3t-pw",
                    "masking must not alter the stored value"
                );
            })
            .unwrap();
    }

    #[test]
    fn dismiss_event_maps_to_close_item() {
        let mut events = Vec::new();
        ConnectionView::to_item_events(&DismissEvent, &mut |event| events.push(event));
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], ItemEvent::CloseItem));
    }

    #[gpui::test]
    async fn clicking_the_kubernetes_checkbox_and_mode_chips_updates_the_built_config(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        window
            .update(cx, |view, window, cx| {
                view.host_editor
                    .update(cx, |ed, cx| ed.set_text("localhost", window, cx));
                view.username_editor
                    .update(cx, |ed, cx| ed.set_text("root", window, cx));
            })
            .unwrap();

        let before = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build");
        assert!(
            !before.uses_kubernetes_tunnel(),
            "a new connection must default to no Kubernetes tunnel"
        );

        let cx = &mut gpui::VisualTestContext::from_window(*window, cx);

        // A real click on the checkbox -- not a direct field assignment --
        // is what must reveal the Kubernetes fields, mirroring the existing
        // SSH/read-only checkbox tests' philosophy of driving the actual
        // event path.
        let checkbox = cx
            .debug_bounds("use-kubernetes-tunnel-checkbox")
            .expect("the Kubernetes tunnel checkbox should be rendered")
            .center();
        cx.simulate_click(checkbox, gpui::Modifiers::none());

        window
            .update(cx, |view, window, cx| {
                view.k8s_context_editor
                    .update(cx, |ed, cx| ed.set_text("prod-cluster", window, cx));
                view.k8s_target_name_editor
                    .update(cx, |ed, cx| ed.set_text("aerospike-0", window, cx));
            })
            .unwrap();

        // A real click on the "Exec" mode chip -- not a direct field
        // assignment -- must switch the mode used when the config is built.
        let exec_chip = cx
            .debug_bounds("chip-Exec (kubectl exec)")
            .expect("the Exec mode chip should be rendered")
            .center();
        cx.simulate_click(exec_chip, gpui::Modifiers::none());

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build");
        assert!(config.uses_kubernetes_tunnel());
        assert_eq!(config.k8s_context.as_deref(), Some("prod-cluster"));
        assert_eq!(config.k8s_target_name, "aerospike-0");
        assert_eq!(
            config.k8s_tunnel_mode,
            db_client::KubernetesTunnelModeKind::Exec,
            "clicking the Exec chip must select Exec mode in the built config"
        );

        // A real click on the "Service" target-kind chip must flip the
        // target from the default Pod to Service.
        let service_chip = cx
            .debug_bounds("chip-Service")
            .expect("the Service target chip should be rendered")
            .center();
        cx.simulate_click(service_chip, gpui::Modifiers::none());

        let config = window
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("config should build");
        assert_eq!(
            config.k8s_target_kind,
            db_client::KubernetesTargetKind::Service,
            "clicking the Service chip must select the Service target kind"
        );
    }

    #[gpui::test]
    async fn kubernetes_tunnel_caveat_only_paints_for_aerospike(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));

        window
            .update(cx, |view, window, cx| {
                view.use_kubernetes_tunnel = true;
                view.set_driver(DatabaseDriver::MySQL, window, cx);
            })
            .unwrap();

        let cx = &mut gpui::VisualTestContext::from_window(*window, cx);
        assert!(
            cx.debug_bounds("k8s-tunnel-caveat").is_none(),
            "MySQL has no cluster peer-discovery caveat and must not render one"
        );

        window
            .update(cx, |view, window, cx| {
                view.set_driver(DatabaseDriver::Aerospike, window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("k8s-tunnel-caveat").is_some(),
            "switching to Aerospike with the Kubernetes tunnel enabled must paint the caveat"
        );
    }

    /// The form opens in a window of the reader's own: one they can drag anywhere
    /// and pull to any size, not a tab filling a pane of the editor. Measured on
    /// the window itself and on what it paints, since a fixed-size view would
    /// keep its size however the window is pulled.
    #[gpui::test]
    async fn the_connection_form_opens_in_a_window_of_its_own(cx: &mut TestAppContext) {
        let (workspace, editor_window, mut editor_cx) = an_editor_window(cx).await;
        let windows_before = editor_cx.update(|_, cx| cx.windows().len());

        let opened = open_the_form(&workspace, None, &mut editor_cx);

        assert_eq!(
            editor_cx.update(|_, cx| cx.windows().len()),
            windows_before + 1,
            "the editor's window is still there, with the form beside it"
        );
        let form_window: gpui::AnyWindowHandle = opened.into();
        assert_ne!(
            form_window, editor_window,
            "the form has a window of its own, not the editor's"
        );

        let mut window_cx = gpui::VisualTestContext::from_window(form_window, &editor_cx.cx);
        window_cx.run_until_parked();
        let narrow = window_cx
            .debug_bounds("connection-view")
            .expect("the form is painted in its window");

        // Pulled wider and taller: what is inside has to follow the window, which
        // a view laid out at a fixed size would not.
        let was = window_cx.update(|window, _| window.bounds().size);
        window_cx.simulate_resize(gpui::size(was.width + px(240.), was.height + px(120.)));
        window_cx.run_until_parked();
        let wide = window_cx
            .debug_bounds("connection-view")
            .expect("the form is still painted after the window was pulled");
        assert!(
            wide.size.width > narrow.size.width + px(200.),
            "the form had to follow the window: {:?} against {:?}",
            narrow.size.width,
            wide.size.width
        );
        assert!(
            wide.size.height > narrow.size.height + px(80.),
            "and follow it downwards too: {:?} against {:?}",
            narrow.size.height,
            wide.size.height
        );

        // Dragging the window itself is the window manager's to do -- the test
        // platform refuses to be asked -- so what is checked here is that there
        // is a bar to drag it by, across the top of the window.
        let bar = window_cx
            .debug_bounds("connection-view-titlebar")
            .expect("the window has a bar to drag it by");
        assert!(
            bar.size.width > wide.size.width - px(4.),
            "the bar spans the window: {:?} against {:?}",
            bar.size.width,
            wide.size.width
        );
        assert!(
            bar.origin.y < wide.origin.y,
            "and sits above the form, not under it: {:?} against {:?}",
            bar.origin.y,
            wide.origin.y
        );
        // macOS draws its own bar, so there is nothing of ours to measure there.
        if !cfg!(target_os = "macos") {
            assert!(
                bar.size.height > px(8.),
                "the bar has to be tall enough to grab: {:?}",
                bar.size
            );
        }
    }

    /// Asking for the same connection while its form is already open brings that
    /// window forward instead of opening a second form over it, which would write
    /// the connection from two places and let the later save quietly win.
    #[gpui::test]
    async fn asking_again_brings_the_open_window_forward(cx: &mut TestAppContext) {
        let (workspace, _editor_window, mut editor_cx) = an_editor_window(cx).await;
        let mut existing = ConnectionConfig::default();
        existing.host = "127.0.0.1".to_string();
        existing.username = "root".to_string();

        let first = open_the_form(&workspace, Some(existing.clone()), &mut editor_cx);
        let after_first = editor_cx.update(|_, cx| cx.windows().len());
        assert_eq!(forms_open(&mut editor_cx), 1, "the form opened");

        let again = open_the_form(&workspace, Some(existing), &mut editor_cx);
        assert_eq!(
            editor_cx.update(|_, cx| cx.windows().len()),
            after_first,
            "the second ask had to reach the open window, not open another one"
        );
        assert_eq!(
            gpui::AnyWindowHandle::from(again),
            gpui::AnyWindowHandle::from(first),
            "and it had to be the very same window"
        );
    }

    /// Cancel closes the window it is in. The editor is left alone: the form is
    /// the reader's own window now, not a tab in the editor's pane.
    #[gpui::test]
    async fn clicking_cancel_closes_the_form_window_and_leaves_the_editor_alone(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _editor_window, mut editor_cx) = an_editor_window(cx).await;
        let windows_before = editor_cx.update(|_, cx| cx.windows().len());
        let opened = open_the_form(&workspace, None, &mut editor_cx);

        let mut window_cx = gpui::VisualTestContext::from_window(opened.into(), &editor_cx.cx);
        window_cx.run_until_parked();
        let cancel = window_cx
            .debug_bounds("cancel-button")
            .expect("the form has a Cancel button")
            .center();
        window_cx.simulate_click(cancel, gpui::Modifiers::none());
        window_cx.run_until_parked();

        // Counted from the editor's window, since the one that was closed can no
        // longer be asked anything.
        assert_eq!(forms_open(&mut editor_cx), 0, "Cancel closed the form");
        assert_eq!(
            editor_cx.update(|_, cx| cx.windows().len()),
            windows_before,
            "and left only the editor's own window"
        );
    }

    /// Escape is Cancel: it closes the form's window, not the editor's.
    #[gpui::test]
    async fn escape_closes_the_form_window_and_leaves_the_editor_alone(cx: &mut TestAppContext) {
        let (workspace, _editor_window, mut editor_cx) = an_editor_window(cx).await;
        let windows_before = editor_cx.update(|_, cx| cx.windows().len());
        let opened = open_the_form(&workspace, None, &mut editor_cx);

        let mut window_cx = gpui::VisualTestContext::from_window(opened.into(), &editor_cx.cx);
        window_cx.run_until_parked();
        window_cx.dispatch_action(menu::Cancel);
        window_cx.run_until_parked();

        assert_eq!(forms_open(&mut editor_cx), 0, "Escape closed the form");
        assert_eq!(
            editor_cx.update(|_, cx| cx.windows().len()),
            windows_before,
            "and left only the editor's own window"
        );
    }

    /// Moving the form out of the pane must not lose anything it held: every
    /// database, field, swatch, chip, checkbox and button that was in the pane is
    /// painted in the window too.
    /// The buttons belong to the window, not to the form: they sit in a bar of
    /// their own under it, and the form scrolling under them leaves them where
    /// they are. Before, they were the last row of the form and scrolled out of
    /// reach with it.
    #[gpui::test]
    async fn the_buttons_sit_in_a_bar_below_the_form(cx: &mut TestAppContext) {
        let (workspace, _editor_window, mut editor_cx) = an_editor_window(cx).await;
        let opened = open_the_form(&workspace, None, &mut editor_cx);
        let mut window_cx = gpui::VisualTestContext::from_window(opened.into(), &editor_cx.cx);
        // Short on purpose: the form has to be taller than the window, or there
        // is nothing to scroll and nothing to prove.
        window_cx.simulate_resize(gpui::size(px(900.), px(520.)));
        window_cx.run_until_parked();

        let footer = window_cx
            .debug_bounds("connection-view-footer")
            .expect("the footer is painted");
        let form = window_cx
            .debug_bounds("connection-view")
            .expect("the form is painted");
        assert!(
            footer.origin.y >= form.origin.y + form.size.height - px(1.),
            "the footer sits under the form rather than inside it: footer at \
             {footer:?}, form {form:?}"
        );

        for button in ["test-connection-button", "cancel-button", "save-button"] {
            let painted = window_cx
                .debug_bounds(button)
                .unwrap_or_else(|| panic!("{button} is painted"));
            assert!(
                painted.origin.y >= footer.origin.y
                    && painted.origin.y + painted.size.height
                        <= footer.origin.y + footer.size.height + px(1.),
                "{button} has to be in the footer, not in the form: {painted:?} \
                 against a footer of {footer:?}"
            );
            // A button rather than a line of text: the fill and the colour
            // cannot be read off the geometry, but the height a large button is
            // laid out at can, and a bare label is nowhere near it.
            assert!(
                painted.size.height >= px(24.),
                "{button} has to be laid out as a button: {painted:?}"
            );
        }

        // Narrow enough that something has to give: the labels beside the
        // buttons, never a button.
        window_cx.simulate_resize(gpui::size(px(700.), px(520.)));
        window_cx.run_until_parked();
        window_cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        window_cx.run_until_parked();
        let narrow_footer = window_cx
            .debug_bounds("connection-view-footer")
            .expect("the footer is painted in a narrow window");
        for button in ["test-connection-button", "cancel-button", "save-button"] {
            let painted = window_cx
                .debug_bounds(button)
                .unwrap_or_else(|| panic!("{button} is painted in a narrow window"));
            let left = window_cx.debug_bounds("connection-view-footer-left");
            assert!(
                painted.origin.x >= narrow_footer.origin.x
                    && painted.origin.x + painted.size.width
                        <= narrow_footer.origin.x + narrow_footer.size.width,
                "{button} must not hang past the edge of the footer, which is what \
                 hanging past the edge of the window means: {painted:?} in a footer \
                 of {narrow_footer:?}, left side {left:?}"
            );
        }
        // A failure the server wrote at length is one more thing that must give
        // way to the buttons rather than push them off the bar.
        let form_view = opened.root(&mut window_cx).expect("the form is there");
        form_view.update_in(&mut window_cx, |view, _window, cx| {
            view.test_state = TestState::Failure(
                "Failed to connect: server closed the connection unexpectedly while \
                 negotiating TLS with instruments-db.example.com:3306, and the \
                 handshake was never completed"
                    .to_string(),
            );
            cx.notify();
        });
        window_cx.run_until_parked();
        window_cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        let with_a_failure = window_cx
            .debug_bounds("connection-view-footer")
            .expect("the footer is painted");
        for button in ["test-connection-button", "cancel-button", "save-button"] {
            let painted = window_cx
                .debug_bounds(button)
                .unwrap_or_else(|| panic!("{button} is painted beside a long failure"));
            assert!(
                painted.origin.x + painted.size.width
                    <= with_a_failure.origin.x + with_a_failure.size.width,
                "{button} must not be pushed off the bar by a long failure: \
                 {painted:?} in a footer of {with_a_failure:?}"
            );
        }
        form_view.update_in(&mut window_cx, |view, _window, cx| {
            view.test_state = TestState::Idle;
            cx.notify();
        });
        window_cx.run_until_parked();

        window_cx.simulate_resize(gpui::size(px(900.), px(520.)));
        window_cx.run_until_parked();
        window_cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        let form = window_cx
            .debug_bounds("connection-form")
            .expect("the form is painted");
        let footer = window_cx
            .debug_bounds("connection-view-footer")
            .expect("the footer is painted");

        // The form scrolls under them and they do not move.
        let before = window_cx
            .debug_bounds("field-Name")
            .expect("the first field is painted");
        window_cx.simulate_mouse_move(form.center(), None, gpui::Modifiers::none());
        window_cx.simulate_event(gpui::ScrollWheelEvent {
            position: form.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-240.))),
            modifiers: gpui::Modifiers::none(),
            touch_phase: gpui::TouchPhase::Moved,
            ..Default::default()
        });
        window_cx.run_until_parked();
        window_cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });

        let after = window_cx
            .debug_bounds("field-Name")
            .expect("the first field is still painted");
        assert!(
            after.origin.y < before.origin.y,
            "the wheel has to have scrolled the form, or the rest proves nothing: \
             {before:?} then {after:?}"
        );
        let footer_after = window_cx
            .debug_bounds("connection-view-footer")
            .expect("the footer is painted");
        assert_eq!(
            footer_after.origin.y, footer.origin.y,
            "and the footer must not have moved with it"
        );
        for button in ["test-connection-button", "cancel-button", "save-button"] {
            let painted = window_cx
                .debug_bounds(button)
                .unwrap_or_else(|| panic!("{button} is still painted"));
            assert!(
                painted.origin.y >= footer_after.origin.y,
                "{button} has to still be in the footer after the form scrolled: \
                 {painted:?}"
            );
        }
    }

    #[test]
    fn a_database_is_found_by_its_name_and_by_what_else_it_is_called() {
        let found = |typed: &str| drivers_matching(typed);
        assert_eq!(found(""), DRIVERS_IN_THE_LIST);
        assert_eq!(found("sap"), [DatabaseDriver::SapHana]);
        assert_eq!(found("sqlserver"), [DatabaseDriver::SqlServer]);
        assert_eq!(found("mssql"), [DatabaseDriver::SqlServer]);
        assert_eq!(found("scylla"), [DatabaseDriver::Cassandra]);
        assert_eq!(found("presto"), [DatabaseDriver::Trino]);
        assert!(found("db2").is_empty());
    }

    /// The list is longer than the window: what is at its end can be picked, and the
    /// form stays where it is.
    #[gpui::test]
    async fn the_last_database_is_picked_without_losing_the_form(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let window = cx.add_window(ConnectionView::new);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.simulate_resize(gpui::size(px(900.), px(560.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.refresh();
                let _ = window.draw(cx);
            });
        };
        draw(&mut cx);
        let last = DRIVERS_IN_THE_LIST
            .last()
            .expect("the list is not empty")
            .to_string();
        let last_row: &'static str = format!("driver-row-{last}").leak();
        let first_row: &'static str = format!("driver-row-{}", DRIVERS_IN_THE_LIST[0]).leak();
        let list = cx.debug_bounds("driver-list").expect("the list is painted");
        let first_field = cx.debug_bounds("field-Name").expect("the form is painted");
        let wheel = |cx: &mut gpui::VisualTestContext, delta: f32| {
            cx.simulate_mouse_move(list.center(), None, gpui::Modifiers::none());
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: list.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
                modifiers: gpui::Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
                ..Default::default()
            });
            draw(cx);
        };
        let is_in_sight = |cx: &mut gpui::VisualTestContext, row: &'static str| {
            cx.debug_bounds(row).is_some_and(|row| {
                row.top() >= list.top() && row.bottom() <= list.bottom() + px(1.)
            })
        };

        assert!(is_in_sight(&mut cx, first_row));
        assert!(
            !is_in_sight(&mut cx, last_row),
            "the list has to be too long"
        );
        wheel(&mut cx, -5_000.);
        assert!(is_in_sight(&mut cx, last_row), "the end is reached");
        let row = cx.debug_bounds(last_row).expect("the last row");
        cx.simulate_click(row.center(), gpui::Modifiers::none());
        draw(&mut cx);
        window
            .read_with(&cx, |view, _| {
                assert_eq!(view.selected_driver.to_string(), last)
            })
            .expect("the window is open");
        assert_eq!(
            cx.debug_bounds("field-Name").map(|field| field.origin),
            Some(first_field.origin),
            "the form has not moved"
        );
        wheel(&mut cx, 5_000.);
        assert!(is_in_sight(&mut cx, first_row), "and so is the beginning");

        let filter = cx.debug_bounds("driver-filter").expect("the filter");
        cx.simulate_click(filter.center(), gpui::Modifiers::none());
        cx.simulate_input("duck");
        draw(&mut cx);
        assert!(is_in_sight(&mut cx, "driver-row-DuckDB"));
        assert!(cx.debug_bounds(first_row).is_none(), "the others are gone");
    }

    #[test]
    fn the_fields_are_called_what_the_service_calls_them() {
        let labels = FieldLabels::of(DatabaseDriver::DynamoDb);
        assert_eq!(labels.username, Some("Access Key ID"));
        assert_eq!(labels.database, Some("Region"));
        assert_eq!(
            FieldLabels::of(DatabaseDriver::MySQL).database,
            Some("Database")
        );
        assert_eq!(FieldLabels::of(DatabaseDriver::Kafka).database, None);
        assert_eq!(
            FieldLabels::of(DatabaseDriver::Databricks).username,
            Some("Warehouse ID or HTTP Path")
        );
        assert_eq!(FieldLabels::of(DatabaseDriver::BigQuery).username, None);
    }

    #[test]
    fn every_driver_is_in_the_list_once() {
        for driver in DatabaseDriver::ALL {
            let times = DRIVERS_IN_THE_LIST
                .iter()
                .filter(|listed| **listed == driver)
                .count();
            assert_eq!(times, 1, "{driver}");
        }
    }

    #[gpui::test]
    async fn a_new_connection_follows_its_driver_until_it_is_typed_in(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));
        let build = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |view, cx| view.build_config(cx))
                .unwrap()
        };
        let choose = |driver: DatabaseDriver, cx: &mut TestAppContext| {
            window
                .update(cx, |view, window, cx| view.set_driver(driver, window, cx))
                .unwrap();
        };

        choose(DatabaseDriver::DuckDb, cx);
        let config = build(cx).expect("no file is a database in memory");
        assert!(config.host.is_empty());
        assert_eq!(config.label, "DuckDB in memory");

        choose(DatabaseDriver::SQLite, cx);
        assert!(build(cx).is_some(), "the default host is taken for a path");

        choose(DatabaseDriver::Kafka, cx);
        window
            .update(cx, |view, window, cx| {
                view.sasl_mechanism = SaslMechanism::ScramSha512;
                view.host_editor.update(cx, |editor, cx| {
                    editor.set_text("one:9092,two:9092", window, cx)
                });
            })
            .unwrap();
        let config = build(cx).expect("the brokers are enough");
        assert_eq!(config.host, "one:9092,two:9092");
        assert_eq!(config.port, 9092);
        assert_eq!(config.username, "");
        assert_eq!(config.sasl_mechanism, SaslMechanism::ScramSha512);
        let edited =
            cx.add_window(|window, cx| ConnectionView::new_with_config(&config, window, cx));
        let again = edited
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("it builds again");
        assert_eq!(again.sasl_mechanism, SaslMechanism::ScramSha512);

        choose(DatabaseDriver::QuestDb, cx);
        let config = build(cx).expect("the address was typed in and stays");
        assert_eq!(config.host, "one:9092,two:9092");
        assert_eq!(config.port, 8812);
        assert_eq!(config.username, "admin");
        assert_eq!(config.sasl_mechanism, SaslMechanism::None);
    }

    #[gpui::test]
    async fn the_settings_of_a_cloud_warehouse_are_kept_only_for_it(cx: &mut TestAppContext) {
        init_test(cx);
        let window = cx.add_window(|window, cx| ConnectionView::new(window, cx));
        let build = |cx: &mut TestAppContext| {
            window
                .read_with(cx, |view, cx| view.build_config(cx))
                .unwrap()
        };

        window
            .update(cx, |view, window, cx| {
                view.set_driver(DatabaseDriver::Snowflake, window, cx);
            })
            .unwrap();
        assert!(build(cx).is_none(), "an account has no default address");
        window
            .update(cx, |view, window, cx| {
                for (editor, text) in [
                    (&view.host_editor, "myorg-myaccount"),
                    (&view.warehouse_editor, "LOAD_WH"),
                    (&view.role_editor, " READER "),
                    (&view.credentials_path_editor, "~/keys/snowflake.p8"),
                    (&view.billing_cap_editor, "3"),
                ] {
                    editor.update(cx, |editor, cx| editor.set_text(text, window, cx));
                }
            })
            .unwrap();
        let config = build(cx).expect("an account is enough");
        assert_eq!(config.port, 443);
        assert_eq!(config.ssl_mode, SslMode::VerifyFull);
        assert_eq!(config.warehouse.as_deref(), Some("LOAD_WH"));
        assert_eq!(config.role.as_deref(), Some("READER"));
        assert_eq!(
            config.credentials_path.as_deref(),
            Some("~/keys/snowflake.p8")
        );

        let edited =
            cx.add_window(|window, cx| ConnectionView::new_with_config(&config, window, cx));
        let again = edited
            .read_with(cx, |view, cx| view.build_config(cx))
            .unwrap()
            .expect("it builds again");
        assert_eq!(again.warehouse, config.warehouse);
        assert_eq!(again.role, config.role);
        assert_eq!(again.credentials_path, config.credentials_path);

        window
            .update(cx, |view, window, cx| {
                view.host_editor
                    .update(cx, |editor, cx| editor.set_text("", window, cx));
                view.set_driver(DatabaseDriver::BigQuery, window, cx);
                view.billing_project_editor
                    .update(cx, |editor, cx| editor.set_text("payer", window, cx));
            })
            .unwrap();
        let config = build(cx).expect("the service has one address");
        assert_eq!(config.host, "bigquery.googleapis.com");
        assert!(config.username.is_empty(), "there is no field for it");
        assert_eq!(config.billing_project.as_deref(), Some("payer"));
        assert_eq!(config.billing_cap_gibibytes, 3);
        assert_eq!(config.warehouse, None);

        window
            .update(cx, |view, window, cx| {
                view.set_driver(DatabaseDriver::MySQL, window, cx);
                view.billing_cap_editor
                    .update(cx, |editor, cx| editor.set_text("lots", window, cx));
            })
            .unwrap();
        let config = build(cx).expect("this machine again");
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.billing_project, None);
        assert_eq!(config.credentials_path, None);
        assert_eq!(config.billing_cap_gibibytes, 10);
    }

    #[gpui::test]
    async fn the_fields_of_a_cloud_warehouse_are_painted_when_it_is_chosen(
        cx: &mut TestAppContext,
    ) {
        let (workspace, _editor_window, mut editor_cx) = an_editor_window(cx).await;
        let opened = open_the_form(&workspace, None, &mut editor_cx);
        let mut window_cx = gpui::VisualTestContext::from_window(opened.into(), &editor_cx.cx);
        window_cx.simulate_resize(gpui::size(px(1200.), px(1800.)));
        window_cx.run_until_parked();

        for (row, shown, hidden) in [
            (
                "driver-row-Snowflake",
                [
                    "field-Account (organization-account)",
                    "field-Username",
                    "field-Private Key File",
                    "field-Warehouse",
                    "field-Role",
                ]
                .as_slice(),
                ["field-Billing Project", "field-Host"],
            ),
            (
                "driver-row-BigQuery",
                [
                    "field-Host",
                    "field-Project or Project.Dataset",
                    "field-Service Account Key or Application Default Credentials File",
                    "field-Billing Project",
                    "field-Billing Cap per Query, GiB (0 for none)",
                ]
                .as_slice(),
                ["field-Warehouse", "field-Username"],
            ),
            (
                "driver-row-Databricks",
                [
                    "field-Warehouse ID or HTTP Path",
                    "field-Access Token, or Client ID:Secret",
                    "field-Catalog or Catalog.Schema",
                ]
                .as_slice(),
                ["field-Billing Project", "field-Username"],
            ),
            (
                "driver-row-Apache Kafka",
                [
                    "field-Bootstrap Servers (separated by commas)",
                    "chip-No SASL",
                    "chip-SCRAM-SHA-512",
                    "chip-Require",
                ]
                .as_slice(),
                ["field-Database", "field-Access Token"],
            ),
            (
                "driver-row-DuckDB",
                ["field-File Path (empty for a database in memory)"].as_slice(),
                ["field-Port", "chip-No SASL"],
            ),
        ] {
            let bounds = window_cx.debug_bounds(row).expect("the row is painted");
            window_cx.simulate_click(bounds.center(), gpui::Modifiers::default());
            window_cx.run_until_parked();
            for selector in shown.iter().copied() {
                assert!(
                    window_cx.debug_bounds(selector).is_some(),
                    "{selector} is painted after a click on {row}"
                );
            }
            for selector in hidden {
                assert!(
                    window_cx.debug_bounds(selector).is_none(),
                    "{selector} has no place after a click on {row}"
                );
            }
        }
    }

    #[gpui::test]
    async fn every_control_the_pane_had_is_painted_in_the_window(cx: &mut TestAppContext) {
        let (workspace, _editor_window, mut editor_cx) = an_editor_window(cx).await;
        let opened = open_the_form(&workspace, None, &mut editor_cx);

        let mut window_cx = gpui::VisualTestContext::from_window(opened.into(), &editor_cx.cx);
        // Given room for the whole form at once, so nothing is missed for sitting
        // below the fold of a window opened at its smallest.
        window_cx.simulate_resize(gpui::size(px(1200.), px(1800.)));
        window_cx.run_until_parked();

        let expected: &[&'static str] = &[
            "driver-row-MySQL",
            "driver-row-PostgreSQL",
            "driver-row-MongoDB",
            "driver-row-Cassandra",
            "driver-row-SQLite",
            "driver-row-Aerospike",
            "driver-row-Redis",
            "driver-row-ClickHouse",
            "driver-row-MariaDB",
            "driver-row-SQL Server",
            "driver-row-CockroachDB",
            "driver-row-Elasticsearch",
            "driver-row-OpenSearch",
            "driver-row-Neo4j",
            "driver-row-Trino",
            "driver-row-DynamoDB",
            "driver-row-InfluxDB",
            "driver-row-Snowflake",
            "driver-row-BigQuery",
            "driver-row-TiDB",
            "driver-row-StarRocks",
            "driver-row-Apache Doris",
            "driver-row-SingleStore",
            "driver-row-TimescaleDB",
            "driver-row-YugabyteDB",
            "driver-row-Greenplum",
            "driver-row-QuestDB",
            "driver-row-Amazon Redshift",
            "driver-row-Valkey",
            "driver-row-Apache Kafka",
            "driver-row-Couchbase",
            "driver-row-SurrealDB",
            "driver-row-etcd",
            "driver-row-Databricks",
            "driver-row-SAP HANA",
            "driver-row-Oracle",
            "driver-row-DuckDB",
            "field-Name",
            "field-Folder",
            "field-Environment Color",
            "env-preset-Local",
            "env-preset-Development",
            "env-preset-Staging",
            "env-preset-Production",
            "env-preset-Neutral",
            "env-preset-none",
            "field-Host",
            "field-Port",
            "field-Username",
            "field-Password",
            "field-Database",
            "chip-Disabled",
            "chip-Require",
            "chip-Verify CA",
            "chip-Verify Full",
            "use-ssh-checkbox",
            "use-kubernetes-tunnel-checkbox",
            "auto-connect-checkbox",
            "read-only-checkbox",
            "test-connection-button",
            "cancel-button",
            "save-button",
        ];
        for selector in expected.iter().copied() {
            assert!(
                window_cx.debug_bounds(selector).is_some(),
                "{selector} was in the pane and has to be painted in the window too"
            );
        }
    }
}
