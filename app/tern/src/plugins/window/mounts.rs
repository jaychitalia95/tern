//! `tern.ui`: a window entry mounts its plugin's UI bundle in the window's
//! named slots (`sidebar.panel`, `statusbar.widget`, `statusbar.popover`,
//! `overlay.modal`, `overlay.panel`, `context.menu`) or in one of its own
//! command lens blocks (`inline.lens`), with no pane behind it. The entry hands
//! the model and hears the bundle's events; the DOM side is
//! [`crate::view::replica::mount`]. A mount naming a host `feed` takes its
//! model from that feed's JSON text instead (`tern.chrome.feed`, crossing
//! with the host's widgets); its events still reach the entry.
//!
//! A mount lives until the entry unmounts it, it is dismissed, its host leaves
//! the window (its lens block closed) or the plugin reloads: the first three
//! call its `closed` handler; a reload drops it with the VM that wanted it.

use std::{cell::RefCell, rc::Rc};

use mlua::{Function, MultiValue, Table, Value};
use serde_json::Value as Json;
use tern_plugins::{
	api::json,
	catalog::UiBundle,
	replica::{UiEvent, slots::Slot},
	vm::Vm,
};

use super::{CALL, Handlers, invoke, valid_name, with};
use crate::{
	session::Session,
	view::{
		Tern,
		replica::mount::{Gone, Mount, Target},
	},
};

/// The host feed a mount takes its model from (`tern.ui.mount`'s `feed`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Feed {
	/// The feed's id within the plugin.
	id:   String,
	/// The host's name or address; `None`: the first host offering it.
	host: Option<String>,
}

/// One `tern.ui.mount` the entry wants shown.
struct Request {
	id:       String,
	/// The `[ui.<name>]` entry it mounts.
	ui:       String,
	target:   Target,
	model:    Json,
	/// Bumped by every `mount` and `update`.
	revision: u64,
	event:    Option<Function>,
	closed:   Option<Function>,
	feed:     Option<Feed>,
}

/// What a window entry asked to have mounted.
#[derive(Default)]
pub(super) struct Requests {
	list: Vec<Request>,
	next: u64,
}

impl Requests {
	/// Takes out request `id`.
	fn remove(&mut self, id: &str) -> Option<Request> {
		let at = self.list.iter().position(|r| r.id == id)?;
		Some(self.list.remove(at))
	}
}

/// What reached a mount since the last poll.
enum Inbound {
	/// The bundle sent an event.
	Event { plugin: String, id: String, event: UiEvent },
	/// It went without the entry asking.
	Gone { plugin: String, id: String, gone: Gone },
}

/// A mount in the window.
struct Open {
	plugin:   String,
	id:       String,
	/// The `[ui.<name>]` entry it runs.
	ui:       String,
	target:   Target,
	revision: u64,
	mount:    Mount,
	feed:     Option<Feed>,
	/// The feed text its model came from last.
	fed:      Option<String>,
}

/// A `closed` handler owed a call.
struct Closing {
	plugin: String,
	closed: Function,
	reason: &'static str,
	error:  Option<String>,
}

/// The window's live mounts (`Window::mounts`).
#[derive(Default)]
pub(super) struct Live {
	open:    Vec<Open>,
	inbox:   Rc<RefCell<Vec<Inbound>>>,
	closing: Vec<Closing>,
}

impl Live {
	/// Plugin `plugin`'s live mount `id`.
	pub(super) fn get_mut(&mut self, plugin: &str, id: &str) -> Option<&mut Mount> {
		self
			.open
			.iter_mut()
			.find(|o| o.plugin == plugin && o.id == id)
			.map(|o| &mut o.mount)
	}

	/// Retires every mount: the VMs that wanted them are going.
	pub(super) fn retire_all(&mut self, app: &mut Tern) {
		for o in self.open.drain(..) {
			o.mount.retire(app);
		}
		self.closing.clear();
		self.inbox.borrow_mut().clear();
	}

	/// Retires plugin `plugin`'s mounts: its VM is going.
	pub(super) fn retire_plugin(&mut self, app: &mut Tern, plugin: &str) {
		let (gone, kept): (Vec<Open>, Vec<Open>) = std::mem::take(&mut self.open)
			.into_iter()
			.partition(|o| o.plugin == plugin);
		self.open = kept;
		for o in gone {
			o.mount.retire(app);
		}
		self.closing.retain(|c| c.plugin != plugin);
		self.inbox.borrow_mut().retain(|i| match i {
			Inbound::Event { plugin: p, .. } | Inbound::Gone { plugin: p, .. } => p != plugin,
		});
	}
}

/// Adds `mount`, `update` and `unmount` to `vm`'s `tern.ui` (beside the view
/// builders), registering into `handlers`; `wake` wakes the window to show a
/// change. `entries`: the names of the package's `[ui.<name>]` entries.
pub(super) fn install(
	vm: &Vm,
	handlers: &Rc<RefCell<Handlers>>,
	wake: stencil_thread::Wake,
	entries: Rc<[String]>,
) -> mlua::Result<()> {
	let lua = vm.lua();
	let ui: Table = vm.api().get("ui")?;
	let h = Rc::clone(handlers);
	let w = wake.clone();
	ui.set(
		"mount",
		lua.create_function(move |_, (id, spec): (String, Table)| {
			let ui = spec
				.get::<Option<String>>("ui")?
				.unwrap_or_else(|| tern_plugins::catalog::MAIN_UI.to_owned());
			if !entries.contains(&ui) {
				return Err(mlua::Error::runtime(format!(
					"tern.ui.mount: the plugin has no ui entry `{ui}`"
				)));
			}
			if !valid_name(&id) {
				return Err(mlua::Error::runtime(format!("tern.ui.mount: bad id `{id}`")));
			}
			let name: String = spec.get("slot")?;
			let slot = Slot::parse(&name)
				.filter(|slot| !slot.pane_scoped())
				.ok_or_else(|| {
					mlua::Error::runtime(format!("tern.ui.mount: `{name}` is not a window slot"))
				})?;
			let target = if slot == Slot::Lens {
				let lens: String = spec.get("lens")?;
				if !valid_name(&lens) {
					return Err(mlua::Error::runtime(format!("tern.ui.mount: bad lens `{lens}`")));
				}
				Target::Lens { pane: crate::plugins::ops::app_id(spec.get("pane")?), lens }
			} else {
				Target::Window(slot)
			};
			let model = json::to_json_at(&spec.get::<Value>("model")?, "model")?;
			let feed = match (spec.get::<Option<String>>("feed")?, spec.get::<Option<String>>("host")?)
			{
				(Some(id), host) => Some(Feed { id, host }),
				(None, None) => None,
				(None, Some(_)) => {
					return Err(mlua::Error::runtime("tern.ui.mount: `host` names a feed's host"));
				},
			};
			let mut h = h.borrow_mut();
			let requests = &mut h.mounts;
			requests.next += 1;
			let request = Request {
				id,
				ui,
				target,
				model,
				revision: requests.next,
				event: spec.get("event")?,
				closed: spec.get("closed")?,
				feed,
			};
			match requests.list.iter_mut().find(|r| r.id == request.id) {
				Some(old) => *old = request,
				None => requests.list.push(request),
			}
			drop(h);
			w.wake();
			Ok(())
		})?,
	)?;
	let h = Rc::clone(handlers);
	let w = wake.clone();
	ui.set(
		"update",
		lua.create_function(move |_, (id, model): (String, Value)| {
			let model = json::to_json_at(&model, "model")?;
			let mut h = h.borrow_mut();
			let requests = &mut h.mounts;
			requests.next += 1;
			let next = requests.next;
			let request = requests
				.list
				.iter_mut()
				.find(|r| r.id == id)
				.ok_or_else(|| mlua::Error::runtime(format!("tern.ui.update: no mount `{id}`")))?;
			request.model = model;
			request.revision = next;
			drop(h);
			w.wake();
			Ok(())
		})?,
	)?;
	let h = Rc::clone(handlers);
	ui.set(
		"unmount",
		lua.create_function(move |_, id: String| {
			let gone = h.borrow_mut().mounts.remove(&id).is_some();
			if gone {
				wake.wake();
			}
			Ok(gone)
		})?,
	)
}

/// Opens, updates and retires the window's mounts to match what the entries
/// want ([`super::settle`], after every plugin call). A mount whose host left
/// the window stays until [`deliver`] reports it.
pub(super) fn sync(app: &mut Tern) {
	if !app.plugins.registry.live {
		return;
	}
	let open = std::mem::take(&mut app.plugins.mounts.open);
	let mut kept = Vec::with_capacity(open.len());
	for mut o in open {
		if !o.mount.attached(&app.ui) {
			kept.push(o);
			continue;
		}
		let want = app
			.plugins
			.registry
			.plugins
			.iter()
			.find(|p| p.vm.id() == o.plugin)
			.and_then(|p| {
				let h = p.handlers.borrow();
				let r = h.mounts.list.iter().find(|r| r.id == o.id)?;
				let model = (r.revision != o.revision).then(|| r.model.clone());
				let bundle = p.ui.iter().find(|b| b.name == r.ui)?;
				// A new incarnation of its connection or a changed approval
				// retires it; it opens again under a fresh lease.
				let current = !o.mount.stale(&app.session, bundle);
				let same = r.target == o.target && r.ui == o.ui && r.feed == o.feed;
				Some((same && current, r.revision, model))
			});
		match want {
			Some((true, revision, model)) => {
				// The entry's model shows only until a feed arrives.
				if let Some(model) = model.filter(|_| o.fed.is_none()) {
					o.mount.update(&mut app.ui, &app.session, model);
				}
				o.revision = revision;
				if let Some(feed) = &o.feed
					&& let Some(model) = feed_model(&app.session, &o.plugin, feed, &mut o.fed)
				{
					o.mount.update(&mut app.ui, &app.session, model);
				}
				kept.push(o);
			},
			_ => o.mount.retire(app),
		}
	}
	let mut fresh: Vec<(String, Rc<UiBundle>, String, Target, u64, Json, Option<Feed>)> = Vec::new();
	for p in &app.plugins.registry.plugins {
		let plugin = p.vm.id();
		for r in &p.handlers.borrow().mounts.list {
			let Some(bundle) = p.ui.iter().find(|b| b.name == r.ui) else {
				continue;
			};
			if !kept.iter().any(|o| o.plugin == plugin && o.id == r.id) && !r.target.waits(app) {
				fresh.push((
					plugin.to_owned(),
					Rc::clone(bundle),
					r.id.clone(),
					r.target.clone(),
					r.revision,
					r.model.clone(),
					r.feed.clone(),
				));
			}
		}
	}
	app.plugins.mounts.open = kept;
	if fresh.is_empty() {
		return;
	}
	let inbox = Rc::clone(&app.plugins.mounts.inbox);
	let wake = stencil_thread::Wake::Later(app.plugins.host.wake.clone());
	for (plugin, bundle, id, target, revision, model, feed) in fresh {
		let mut fed = None;
		let model = feed
			.as_ref()
			.and_then(|feed| feed_model(&app.session, &plugin, feed, &mut fed))
			.unwrap_or(model);
		let sink = {
			let (inbox, wake, plugin, id) =
				(Rc::clone(&inbox), wake.clone(), plugin.clone(), id.clone());
			Rc::new(move |event: &UiEvent| {
				inbox.borrow_mut().push(Inbound::Event {
					plugin: plugin.clone(),
					id:     id.clone(),
					event:  event.clone(),
				});
				wake.wake();
			}) as tern_plugins::replica::ServiceSink
		};
		let gone = {
			let (inbox, wake, plugin, id) =
				(Rc::clone(&inbox), wake.clone(), plugin.clone(), id.clone());
			Rc::new(move |gone: Gone| {
				inbox
					.borrow_mut()
					.push(Inbound::Gone { plugin: plugin.clone(), id: id.clone(), gone });
				wake.wake();
			}) as Rc<dyn Fn(Gone)>
		};
		match Mount::open(app, &plugin, &id, &target, &bundle, model, sink, gone) {
			Ok(mount) => app.plugins.mounts.open.push(Open {
				plugin,
				id,
				ui: bundle.name.clone(),
				target,
				revision,
				mount,
				feed,
				fed,
			}),
			Err(error) => {
				tracing::warn!(plugin, mount = id, %error, "plugin window mount failed");
				let closed = take_request(app, &plugin, &id).and_then(|r| r.closed);
				if let Some(closed) = closed {
					app.plugins.mounts.closing.push(Closing {
						plugin,
						closed,
						reason: "failed",
						error: Some(error),
					});
				}
				wake.wake();
			},
		}
	}
}

/// Keeps the open mounts' shared native leaves live ([`super::poll`], after
/// every render): a source that went or a reconnect releases them.
pub(super) fn refresh(app: &mut Tern) {
	for o in &mut app.plugins.mounts.open {
		if o.mount.attached(&app.ui) {
			o.mount.refresh(&mut app.ui, &app.session);
		}
	}
}

/// Feed `feed`'s model from the host offering plugin `plugin`'s feed (the
/// named one, else the first) when its text differs from `fed` (the text the
/// mount shows), which becomes it. `None` when unchanged or no host offers it,
/// as while a host attaches again: the mount keeps the model it has.
fn feed_model(
	session: &Session,
	plugin: &str,
	feed: &Feed,
	fed: &mut Option<String>,
) -> Option<Json> {
	let text = session
		.hosts()
		.iter()
		.filter(|h| {
			feed
				.host
				.as_deref()
				.is_none_or(|name| h.name.eq_ignore_ascii_case(name) || h.address() == name)
		})
		.find_map(|h| {
			h.plugins
				.widgets
				.iter()
				.filter(|w| w.plugin == plugin && w.id == feed.id)
				.find_map(|w| w.feed.as_deref())
		})?;
	if fed.as_deref() == Some(text) {
		return None;
	}
	*fed = Some(text.to_owned());
	serde_json::from_str(text)
		.inspect_err(|error| {
			tracing::warn!(plugin, feed = feed.id, %error, "plugin feed is not JSON");
		})
		.ok()
}

/// Takes request `id` out of plugin `plugin`'s.
fn take_request(app: &Tern, plugin: &str, id: &str) -> Option<Request> {
	app.plugins
		.registry
		.plugins
		.iter()
		.find(|p| p.vm.id() == plugin)?
		.handlers
		.borrow_mut()
		.mounts
		.remove(id)
}

/// Hands the entries what reached their mounts since the last poll
/// ([`super::poll`]): the bundles' events to the `event` handlers, then a
/// dismissal, a host leaving the window or a mount that failed to open to the
/// `closed` handlers, the mount and its request gone first.
pub(super) fn deliver(app: &mut Tern) {
	let inbound = std::mem::take(&mut *app.plugins.mounts.inbox.borrow_mut());
	let mut events: Vec<(String, Function, UiEvent)> = Vec::new();
	for item in inbound {
		match item {
			Inbound::Event { plugin, id, event } => {
				let func = app
					.plugins
					.registry
					.plugins
					.iter()
					.find(|p| p.vm.id() == plugin)
					.and_then(|p| {
						let h = p.handlers.borrow();
						h.mounts.list.iter().find(|r| r.id == id)?.event.clone()
					});
				if let Some(func) = func {
					events.push((plugin, func, event));
				}
			},
			Inbound::Gone { plugin, id, gone } => {
				let open = &mut app.plugins.mounts.open;
				let Some(at) = open.iter().position(|o| o.plugin == plugin && o.id == id) else {
					continue;
				};
				// Its own retirement (a target change) unmounted an older
				// subtree of the same id: the mount stands.
				if gone == Gone::Detached && open[at].mount.attached(&app.ui) {
					continue;
				}
				let o = app.plugins.mounts.open.remove(at);
				o.mount.retire(app);
				if let Some(closed) = take_request(app, &plugin, &id).and_then(|r| r.closed) {
					app.plugins.mounts.closing.push(Closing {
						plugin,
						closed,
						reason: gone.name(),
						error: None,
					});
				}
			},
		}
	}
	let closing = std::mem::take(&mut app.plugins.mounts.closing);
	if events.is_empty() && closing.is_empty() {
		return;
	}
	with(app, true, |w, app| {
		for (plugin, func, event) in &events {
			let Some(p) = w.registry.plugins.iter().find(|p| p.vm.id() == plugin) else {
				continue;
			};
			let args = |lua: &mlua::Lua| -> mlua::Result<MultiValue> {
				Ok(MultiValue::from_vec(vec![Value::Table(event.table(lua)?)]))
			};
			invoke(p, app, "ui event", CALL, func, args, |_| Ok(()));
		}
		for c in &closing {
			let Some(p) = w.registry.plugins.iter().find(|p| p.vm.id() == c.plugin) else {
				continue;
			};
			let args = |lua: &mlua::Lua| -> mlua::Result<MultiValue> {
				let error = match &c.error {
					Some(error) => Value::String(lua.create_string(error)?),
					None => Value::Nil,
				};
				Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(c.reason)?), error]))
			};
			invoke(p, app, "ui closed", CALL, &c.closed, args, |_| Ok(()));
		}
	});
}

#[cfg(test)]
mod tests {
	use tern_plugins::catalog::UiBundle;

	use super::super::*;
	use crate::{
		session::Session,
		settings::{Layout, Settings, TabOrientation},
	};

	const UI: &str = r#"return {
		mount = function(ui, model)
			ui.el("go", "", "button")
			ui.text("go", model.label)
			ui.bind("go", "click")
			ui.el("q", "", "input")
		end,
		update = function(ui, model) ui.text("go", model.label) end,
	}"#;

	/// A second entry: what its leases reach, shown as text.
	const SIDE: &str = r#"return {
		mount = function(ui, model)
			ui.el("t", "", "p")
			local ok = pcall(ui.cap.call, "session", "panes")
			ui.text("t", ok and "session" or "denied")
			for token in model.nativeLeaves or {} do ui.el(token, "", "section"); ui.embed(token, "native", token) end
		end,
	}"#;

	/// A window running plugin `side`'s window entry `entry`, its package
	/// carrying the `[ui.main]` bundle [`UI`] and `[ui.side]` [`SIDE`].
	fn window(entry: &str) -> (Tern, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tmp");
		std::fs::write(dir.path().join("window.luau"), entry).expect("entry");
		let package = Package {
			dir: dir.path().to_path_buf(),
			manifest: manifest::Manifest {
				schema: 1,
				id: String::from("side"),
				name: String::from("Side"),
				version: String::from("0.1.0"),
				window: Some(String::from("window.luau")),
				ui: [("main", "ui.luau"), ("side", "side.luau")]
					.map(|(name, entry)| {
						(name.to_owned(), manifest::UiDecl {
							entry: entry.to_owned(),
							..Default::default()
						})
					})
					.into(),
				..manifest::Manifest::default()
			},
			ui: vec![
				UiBundle { name: "main".into(), source: UI.to_owned(), ..UiBundle::default() }.sealed(),
				UiBundle {
					name: "side".into(),
					source: SIDE.to_owned(),
					native_resources: tern_plugins::catalog::NativeResources {
						terminal: true,
						web:      false,
					},
					capabilities: vec!["session".into(), "clipboard".into()],
					..UiBundle::default()
				}
				.sealed(),
			],
			..Package::default()
		};
		let paths = Paths { plugins: dir.path().to_path_buf(), data: dir.path().join("data") };
		let plugin = WindowPlugin::start(
			&package,
			"window.luau",
			&paths,
			"test",
			stencil_thread::Wake::Noop,
			tern_plugins::clock::Clock::default(),
			&Children::default(),
		)
		.expect("the entry loads");
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		crate::caps::window::set_wake(&mut app, stencil_thread::Wake::Noop);
		app.plugins = Window {
			registry: Registry { plugins: vec![plugin], live: true, ..Registry::default() },
			..Window::default()
		};
		app.plugins.rebuild();
		settle(&mut app);
		(app, dir)
	}

	/// Plugin `side`'s mount `id`.
	fn mounted(app: &Tern, id: &str) -> Option<stencil_ui::NodeId> {
		let selector = format!(".plugin-mount[data-plugin=side][data-mount={id}]");
		app.ui
			.query_all(&selector)
			.expect("parses")
			.first()
			.copied()
	}

	/// Plugin `side`'s mount `panel`.
	fn panel(app: &Tern) -> Option<stencil_ui::NodeId> {
		mounted(app, "panel")
	}

	/// The text of mount `id`'s button.
	fn label_of(app: &Tern, id: &str) -> String {
		let node = mounted(app, id).expect("mounted");
		let button = app.ui.query_all_in(node, "button").expect("parses")[0];
		app.ui.text_content(button)
	}

	/// The text of mount `panel`'s button.
	fn label(app: &Tern) -> String {
		label_of(app, "panel")
	}

	#[test]
	fn a_sidebar_mount_opens_no_pane_and_outlives_tab_switches() {
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("panel", { slot = "sidebar.panel", model = { label = "One" } })"#,
		);
		let panes = app.session.panes.len();
		let tabs = app.session.tabs.len();
		let node = panel(&app).expect("mounted");
		let sidebar = app.regions.sidebar;
		assert!(app.ui.inclusive_ancestors(node).any(|n| n == sidebar), "in the sidebar");
		assert!(
			!app
				.ui
				.inclusive_ancestors(node)
				.any(|n| app.ui.has_class(n, "tn-pane")),
			"no pane owns it"
		);
		assert_eq!((app.session.panes.len(), app.session.tabs.len()), (panes, tabs));
		assert_eq!(label(&app), "One");
		app.session.new_tab();
		app.render();
		app.session.select_tab(0);
		app.render();
		assert_eq!(panel(&app), Some(node), "a tab switch keeps the node");
		assert!(app.ui.attr(node, "hidden").is_none(), "and never hides it");
	}

	#[test]
	fn a_right_column_mount_lands_in_the_right_column_only() {
		let (app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("panel", { slot = "sidebar.right", model = { label = "Right" } })"#,
		);
		let node = panel(&app).expect("mounted");
		let ancestors = || app.ui.inclusive_ancestors(node);
		assert!(ancestors().any(|n| n == app.regions.right), "in the right column");
		assert!(!ancestors().any(|n| n == app.regions.sidebar), "not in the tab column");
		assert_eq!(label(&app), "Right");
	}

	#[test]
	fn a_left_column_mount_lands_in_the_left_column_only() {
		let (app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("panel", { slot = "sidebar.left", model = { label = "Left" } })"#,
		);
		let node = panel(&app).expect("mounted");
		let ancestors = || app.ui.inclusive_ancestors(node);
		assert!(ancestors().any(|n| n == app.regions.left), "in the left column");
		assert!(!ancestors().any(|n| n == app.regions.sidebar), "not in the tab column");
		assert_eq!(label(&app), "Left");
	}

	/// Both columns, mounted, stand beside the panel in every layout, the left
	/// one only where no tabs run down that edge, at the widths the plugin's
	/// own sheet sets; the phone shell shows neither and its panel keeps the
	/// whole width.
	#[test]
	fn the_columns_stand_beside_the_panel_and_leave_side_tabs_and_the_phone_alone() {
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("a", { slot = "sidebar.left", model = { label = "Left" } })
			tern.ui.mount("b", { slot = "sidebar.right", model = { label = "Right" } })
			tern.css("widths", [[
				html:root.tabs-h:has(#sidebar-left > *) { --tn-left-w: 316px; }
				html:root:has(#sidebar-right > *) { --tn-right-w: 240px; }
			]])"#,
		);
		let mut now = 0.0;
		let mut boxes = |app: &mut Tern| {
			app.render();
			now += 1000.0;
			app.ui.update(now);
			let [left, panel, right] = [app.regions.left, app.regions.panel, app.regions.right]
				.map(|node| app.ui.rect(node).raw());
			(left, panel, right)
		};
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		for layout in Layout::ALL {
			for tabs in [TabOrientation::Horizontal, TabOrientation::Vertical] {
				app.session.settings.layout = layout;
				app.session.settings.tabs = tabs;
				let (left, panel, right) = boxes(&mut app);
				let shown = layout != Layout::Rail && tabs == TabOrientation::Horizontal;
				let at = format!("{layout:?} {tabs:?}: {left:?} {panel:?} {right:?}");
				assert_eq!(left.w, if shown { 316.0 } else { 0.0 }, "{at}");
				assert!(panel.x >= left.x + left.w, "{at}");
				assert!(panel.x + panel.w <= right.x, "{at}");
				assert_eq!((right.x, right.w), (1040.0, 240.0), "{at}");
			}
		}
		app.ui.set_viewport(390.0, 844.0, 1.0);
		crate::view::phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone shell");
		let (left, panel, right) = boxes(&mut app);
		assert_eq!((left.w, panel.w, right.w), (0.0, 390.0, 0.0));
	}

	/// The right column starts where a strip along the top ends, level with
	/// Float's and Studio's stage and with the foot of Tiles' bar, at any font
	/// size and with the side tabs hidden or the window's controls drawn.
	#[test]
	fn the_right_column_starts_level_with_the_stage() {
		use stencil_kit::chrome::controls::Controls;
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("b", { slot = "sidebar.right", model = { label = "Right" } })"#,
		);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let [stage, bar] =
			[".tn-stage", "#tabbar"].map(|s| app.ui.query_all(s).expect("a selector")[0]);
		let mut now = 0.0;
		for controls in [None, Some(Controls::Lights), Some(Controls::Buttons)] {
			if let Some(controls) = controls {
				crate::view::csd::force(&mut app, controls);
			}
			for layout in [Layout::Float, Layout::Tiles, Layout::Studio] {
				for (tabs, autohide) in [
					(TabOrientation::Horizontal, false),
					(TabOrientation::Vertical, false),
					(TabOrientation::Vertical, true),
				] {
					for font_size in [13, 18] {
						app.session.settings.layout = layout;
						app.session.settings.tabs = tabs;
						app.session.settings.tabs_autohide = autohide;
						app.session.settings.font_size = font_size;
						app.render();
						now += 1000.0;
						app.ui.update(now);
						let under = if layout == Layout::Tiles {
							let bar = app.ui.rect(bar).raw();
							bar.y + bar.h
						} else {
							app.ui.rect(stage).raw().y
						};
						let top = app.ui.rect(app.regions.right).raw().y;
						assert!(
							(top - under).abs() < 0.5,
							"{controls:?} {layout:?} {tabs:?} hidden={autohide} {font_size}px: {top} \
							 under {under}"
						);
					}
				}
			}
		}
	}

	#[test]
	fn an_update_patches_the_mount_and_unmount_or_reload_retires_it() {
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("panel", { slot = "statusbar.widget", model = { label = "One" } })
			tern.bind("cmd+1", function() tern.ui.update("panel", { label = "Two" }) end)
			tern.bind("cmd+2", function() tern.ui.unmount("panel") end)"#,
		);
		let node = panel(&app).expect("mounted");
		assert!(run_action(&mut app, "plugin.side.bind.0"));
		assert_eq!(panel(&app), Some(node), "an update keeps the node");
		assert_eq!(label(&app), "Two");
		assert!(run_action(&mut app, "plugin.side.bind.1"));
		assert_eq!(panel(&app), None);
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("panel", { slot = "overlay.modal", model = { label = "One" } })"#,
		);
		let node = panel(&app).expect("mounted");
		assert_eq!(app.ui.top_layer(), Some(node), "a modal floats");
		let mut window = std::mem::take(&mut app.plugins);
		window.mounts.retire_plugin(&mut app, "side");
		app.plugins = window;
		assert_eq!(panel(&app), None, "the VM's mounts go with it");
		assert_eq!(app.ui.top_layer(), None);
	}

	#[test]
	fn a_bundle_event_reaches_the_entry_and_a_dismissal_calls_closed() {
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			local heard = "none"
			tern.ui.mount("panel", {
				slot = "context.menu",
				model = { label = "One" },
				event = function(ev) heard = ev.key .. ":" .. ev.ev end,
				closed = function(reason)
					tern.ui.mount("seen", {
						slot = "statusbar.widget",
						model = { label = heard .. "|" .. reason },
					})
				end,
			})"#,
		);
		let node = panel(&app).expect("mounted");
		assert_eq!(app.ui.top_layer(), Some(node), "a menu floats");
		let button = app.ui.query_all_in(node, "button").expect("parses")[0];
		app.ui.click(button);
		app.ui.dismiss_top_layer();
		poll(&mut app);
		assert_eq!(panel(&app), None, "a dismissed menu is retired");
		assert_eq!(label_of(&app, "seen"), "go:click|dismissed");
	}

	/// Regression: Escape reached the focused terminal's program instead of
	/// dismissing a floating mount, whose layer left the keys to the window.
	#[test]
	fn escape_dismisses_a_floating_mount_over_a_focused_terminal() {
		for slot in ["statusbar.popover", "context.menu", "overlay.modal"] {
			let (mut app, _dir) = window(&format!(
				r#"local tern = require("tern")
				tern.ui.mount("panel", {{
					slot = "{slot}",
					model = {{ label = "One" }},
					closed = function(reason)
						tern.ui.mount("seen", {{ slot = "statusbar.widget", model = {{ label = reason }} }})
					end,
				}})"#
			));
			let node = panel(&app).expect("mounted");
			assert_eq!(app.ui.top_layer(), Some(node), "{slot} floats");
			// The focused pane runs a program, which hears what Escape the
			// window leaves it.
			let pane = app.session.focus_id().expect("a pane");
			app.session.pane_mut(pane).expect("the pane").term = Some(stencil_term::Terminal::remote(
				stencil_term::Screen::new(80, 24),
				crate::session::tests::Played,
				&stencil_term::Inbox::new(),
			));
			app.ui.set_viewport(1280.0, 800.0, 1.0);
			app.render();
			let input = app.stage.grid(&app.ui, pane).expect("its grid").input();
			app.ui.focus(input);
			crate::view::extrakeys::press_key(&mut app, stencil_ui::Key::Escape);
			app.drain_deferred();
			poll(&mut app);
			assert_eq!(panel(&app), None, "Escape dismisses a {slot} mount");
			assert_eq!(label_of(&app, "seen"), "dismissed", "{slot}");
		}
	}

	/// Lets the window take what landed and draw a frame.
	fn frame(app: &mut Tern) {
		app.ui.dispatch_pending();
		app.drain_deferred();
		poll(app);
		app.render();
		app.ui.update(app.ui.now + 16.0);
		app.ui.run_callbacks();
		app.drain_deferred();
	}

	/// `event` as the window hands it over (the blocks' programs lent to
	/// their grids), then a frame.
	fn send(app: &mut Tern, event: stencil_ui::InputEvent) {
		stencil_window::Doc::ui(app).handle_input(event);
		frame(app);
	}

	/// A primary press and release at `(x, y)`, as a pointer makes them.
	fn press(app: &mut Tern, (x, y): (f32, f32)) {
		use stencil_ui::{InputEvent, Modifiers, Pointer, PointerButton};

		let (button, pointer, mods) = (PointerButton::Primary, Pointer::MOUSE, Modifiers::default());
		send(app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		send(app, InputEvent::PointerUp { x, y, button, pointer, mods });
	}

	/// A plain `key` pressed where the keys are.
	fn key(app: &mut Tern, key: stencil_ui::Key) {
		send(app, stencil_ui::InputEvent::KeyDown {
			key,
			mods: stencil_ui::Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		});
	}

	/// `text` typed where the keys are.
	fn type_text(app: &mut Tern, text: &str) {
		send(app, stencil_ui::InputEvent::Text(text.to_owned()));
	}

	/// Mount `node`'s field.
	fn field(app: &Tern, node: stencil_ui::NodeId) -> stencil_ui::NodeId {
		app.ui.query_all_in(node, "input").expect("parses")[0]
	}

	/// The center of `node`'s box.
	fn center(app: &mut Tern, node: stencil_ui::NodeId) -> (f32, f32) {
		app.ui.rect(node).raw().center().into()
	}

	/// Gives the focused block a program whose input the receiver gets, in
	/// a laid-out window.
	fn typing(app: &mut Tern) -> (u64, flume::Receiver<Vec<u8>>) {
		struct Input(flume::Sender<Vec<u8>>);
		impl stencil_term::Link for Input {
			fn write(&mut self, bytes: &[u8]) {
				let _ = self.0.send(bytes.to_vec());
			}

			fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

			fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
				self.write(text.as_bytes());
			}

			fn exit_status(&mut self) -> Option<i32> {
				None
			}

			fn clear(&mut self) {}
		}

		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let pane = app.session.focus_id().expect("a block");
		let (tx, rx) = flume::unbounded();
		let mut term = stencil_term::Terminal::remote(
			stencil_term::Screen::new(80, 24),
			Input(tx),
			&stencil_term::Inbox::new(),
		);
		term.respond(|_| {});
		app.session.pane_mut(pane).expect("the block").term = Some(term);
		frame(app);
		rx.drain().for_each(drop);
		(pane, rx)
	}

	/// Whether block `id`'s grid reads the keys.
	fn keyed(app: &mut Tern, id: u64) -> bool {
		let Tern { ui, stage, .. } = app;
		stage.grid(ui, id).is_some_and(|g| g.focused(ui))
	}

	/// What the program got since the last look.
	fn typed(rx: &flume::Receiver<Vec<u8>>) -> Vec<u8> {
		rx.drain().flatten().collect()
	}

	#[test]
	fn overlay_panel_floats_without_trapping_input_or_light_dismissing() {
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			local heard = ""
			tern.ui.mount("panel", {
				slot = "overlay.panel",
				model = { label = "Float" },
				event = function(ev) heard = ev.key .. ":" .. ev.ev end,
				closed = function(reason)
					tern.ui.mount("seen", {
						slot = "statusbar.widget",
						model = { label = heard .. "|" .. reason },
					})
				end,
			})"#,
		);
		let (pane, rx) = typing(&mut app);
		let node = panel(&app).expect("mounted");
		assert_eq!(app.ui.top_layer(), Some(node), "an overlay panel floats");
		assert_eq!(
			app.ui.input_trap(),
			stencil_ui::top_layer::InputTrap::None,
			"an overlay panel never traps background input"
		);
		assert!(app.ui.is_native_hole(node), "an overlay panel carves a native hole above webviews");
		// A press on the block outside it reaches the block and leaves it open.
		let root = app.stage.pane_root(pane).expect("the block's view");
		let at = center(&mut app, root);
		let hit = app.ui.hit_test(at.0, at.1).expect("something is there");
		assert!(!app.ui.inclusive_ancestors(hit).any(|n| n == node), "the press misses the panel");
		press(&mut app, at);
		assert_eq!(panel(&app), Some(node), "outside presses do not dismiss an overlay panel");
		assert!(keyed(&mut app, pane), "the press gave the block the keys");
		type_text(&mut app, "a");
		assert_eq!(typed(&rx), b"a", "and typing reaches its program");
		// A press on its button reaches the bundle; Escape in its field
		// dismisses it.
		let button = app.ui.query_all_in(node, "button").expect("parses")[0];
		let at = center(&mut app, button);
		press(&mut app, at);
		let input = field(&app, node);
		let at = center(&mut app, input);
		press(&mut app, at);
		assert_eq!(app.ui.focused(), Some(input), "a press in its field gives it the keys");
		key(&mut app, stencil_ui::Key::Escape);
		assert_eq!(panel(&app), None, "Escape dismisses an overlay panel");
		assert_eq!(label_of(&app, "seen"), "go:click|dismissed");
		assert!(keyed(&mut app, pane), "the keys it held went back to the block");
		type_text(&mut app, "b");
		assert_eq!(typed(&rx), b"b");
	}

	#[test]
	fn an_overlay_panel_stays_under_a_dialog_open_before_it() {
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			tern.bind("cmd+1", function()
				tern.ui.mount("panel", { slot = "overlay.panel", model = { label = "Float" } })
			end)"#,
		);
		typing(&mut app);
		crate::view::palette::open(&mut app);
		frame(&mut app);
		assert!(crate::view::palette::is_open(&app));
		let dialog = app.ui.top_layer().expect("the palette");
		assert!(run_action(&mut app, "plugin.side.bind.0"));
		frame(&mut app);
		let node = panel(&app).expect("mounted");
		let button = app.ui.query_all_in(node, "button").expect("parses")[0];
		assert_eq!(app.ui.top_layer(), Some(dialog), "the dialog keeps Escape");
		assert!(!app.ui.layer_allows(button), "and the panel takes no input meanwhile");
		key(&mut app, stencil_ui::Key::Escape);
		for _ in 0..30 {
			frame(&mut app);
		}
		assert!(!crate::view::palette::is_open(&app), "Escape closed the dialog");
		assert_eq!(panel(&app), Some(node), "not the panel under it");
		assert_eq!(app.ui.top_layer(), Some(node));
		assert!(app.ui.layer_allows(button));
	}

	#[test]
	fn unmounting_a_focused_overlay_panel_gives_the_keys_back_to_the_block() {
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("panel", { slot = "overlay.panel", model = { label = "Float" } })
			tern.bind("cmd+1", function() tern.ui.unmount("panel") end)"#,
		);
		let (pane, rx) = typing(&mut app);
		let node = panel(&app).expect("mounted");
		let input = field(&app, node);
		let at = center(&mut app, input);
		press(&mut app, at);
		assert_eq!(app.ui.focused(), Some(input), "the panel's field has the keys");
		assert!(run_action(&mut app, "plugin.side.bind.0"));
		frame(&mut app);
		assert_eq!(panel(&app), None);
		assert!(keyed(&mut app, pane), "they went back to the block");
		type_text(&mut app, "x");
		assert_eq!(typed(&rx), b"x");
	}

	#[test]
	fn an_overlay_panel_sits_top_right_until_its_plugin_places_it() {
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("panel", { slot = "overlay.panel", model = { label = "Float" } })"#,
		);
		typing(&mut app);
		let node = panel(&app).expect("mounted");
		let rect = app.ui.rect(node).raw();
		assert!((rect.x + rect.w - (1280.0 - 12.0)).abs() < 0.5, "top right by default: {rect:?}");
		let desktop = rect.y;
		// The phone shell's top bar is taller: the panel clears it.
		let root = app.ui.root();
		app.ui.add_class(root, "tn-phone");
		frame(&mut app);
		assert!(app.ui.rect(node).raw().y > desktop, "below the phone's top bar");
		app.ui.remove_class(root, "tn-phone");
		// A plugin's own `:scope` rule moves it to another corner.
		app.ui.add_sheet(
			"plugin:local:side:styles",
			"@scope (.plugin-mount[data-plugin=\"side\"][data-ui=\"main\"]) {\n:scope { top: auto; \
			 right: auto; left: 12px; bottom: 12px; }\n}",
		);
		frame(&mut app);
		let rect = app.ui.rect(node).raw();
		assert!((rect.x - 12.0).abs() < 0.5, "the plugin's corner: {rect:?}");
		assert!((rect.y + rect.h - (800.0 - 12.0)).abs() < 0.5, "the plugin's corner: {rect:?}");
	}

	#[test]
	fn mounts_name_their_entry_and_lease_only_approved_capabilities() {
		let entry = r#"local tern = require("tern")
			local ok, err = pcall(tern.ui.mount, "x", { ui = "nope", slot = "sidebar.panel", model = {} })
			assert(not ok and string.find(tostring(err), "no ui entry", 1, true))
			tern.ui.mount("panel", { slot = "statusbar.widget", model = { label = "Main" } })
			tern.ui.mount("other", { ui = "side", slot = "sidebar.panel", model = {} })"#;
		let (mut app, _dir) = window(entry);
		assert_eq!(label(&app), "Main", "`main` when none is named");
		let other = mounted(&app, "other").expect("the named entry mounts");
		assert_eq!(
			app.ui
				.attr(other, "data-ui")
				.and_then(|v| v.text())
				.as_deref(),
			Some("side")
		);
		assert_eq!(app.ui.text_content(other), "denied", "declared, not yet approved");
		// Approving re-leases the mount: it opens again under the new scope.
		app.session
			.settings
			.plugin_grants
			.insert("side/side".into(), vec!["session".into()]);
		settle(&mut app);
		let other = mounted(&app, "other").expect("open again");
		assert_eq!(app.ui.text_content(other), "session");
		let main = panel(&app).expect("main stays");
		assert_eq!(
			app.ui
				.attr(main, "data-ui")
				.and_then(|v| v.text())
				.as_deref(),
			Some("main")
		);
	}

	#[test]
	fn a_window_mount_gets_native_leaves_through_the_host_picker_only() {
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("other", { ui = "side", slot = "sidebar.panel", model = { nativeLeaves = { log = { kind = "terminal" } } } })"#,
		);
		use crate::view::replica::{Resource, attach_mount_from_window};
		struct Quiet;
		impl stencil_term::Link for Quiet {
			fn write(&mut self, _: &[u8]) {}

			fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

			fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

			fn exit_status(&mut self) -> Option<i32> {
				None
			}

			fn clear(&mut self) {}
		}
		let node = mounted(&app, "other").expect("mounted with a terminal request");
		let picker = app.ui.query_all_in(node, "button").expect("parses");
		assert_eq!(
			picker.len(),
			1,
			"the host's own source picker, no pane behind the mount: {:?}",
			app.ui.text_content(node)
		);
		// A real terminal on this connection is the valid source.
		let source = app.session.focus_id().expect("a pane");
		app.session.pane_mut(source).expect("the pane").term = Some(stencil_term::Terminal::remote(
			stencil_term::Screen::new(80, 24),
			Quiet,
			&stencil_term::Inbox::new(),
		));
		let mirrors = |app: &Tern| app.ui.query_all_in(node, ".tv-mini").expect("parses").len();
		assert_eq!(mirrors(&app), 0, "asking grants nothing");
		// Each denial below holds that valid source and fails at the
		// recipient's own authority: whose mount it is, what it declared,
		// which connection the source is on.
		assert_eq!(
			attach_mount_from_window(
				&mut app,
				"other-plugin",
				"other",
				"log",
				Resource::Terminal,
				source
			),
			Err("no such mount of this plugin".into())
		);
		assert_eq!(
			attach_mount_from_window(&mut app, "side", "other", "log", Resource::Web, source),
			Err("resource not declared by recipient".into())
		);
		assert_eq!(
			attach_mount_from_window(
				&mut app,
				"side",
				"other",
				"log",
				Resource::Terminal,
				crate::session::hosts::tagged(1, source)
			),
			Err("native resource is on another connection".into())
		);
		assert_eq!(
			attach_mount_from_window(&mut app, "side", "other", "nope", Resource::Terminal, source),
			Err("unknown resource request in this instance".into())
		);
		assert_eq!(mirrors(&app), 0);
		attach_mount_from_window(&mut app, "side", "other", "log", Resource::Terminal, source)
			.expect("its own mount, a declared resource, a pane on its connection");
		assert_eq!(mirrors(&app), 1, "the mirror shows in the mount, no pane behind it");
		// The grant ends with the mount.
		let mut window = std::mem::take(&mut app.plugins);
		window.mounts.retire_plugin(&mut app, "side");
		app.plugins = window;
		assert!(app.ui.query_all(".tv-mini").expect("parses").is_empty());
	}

	/// A feed mount shows the entry's model until its host's feed arrives,
	/// then each new text of it in place, and keeps the last while the host
	/// offers none; its events reach the entry's `event` as any mount's, and
	/// the bar never offers the feed.
	#[test]
	fn a_feed_mount_takes_its_model_from_the_hosts_feed() {
		let (mut app, _dir) = window(
			r#"local tern = require("tern")
			tern.ui.mount("panel", {
				slot = "sidebar.left",
				feed = "left",
				model = { label = "Waiting" },
				event = function(ev)
					tern.ui.mount("seen", { slot = "statusbar.widget", model = { label = ev.key .. ":" .. ev.ev } })
				end,
			})"#,
		);
		assert_eq!(label(&app), "Waiting");
		let feed = |text: &str| {
			vec![tern_plugins::widget::HostWidget {
				plugin: "side".into(),
				id: "left".into(),
				name: "left".into(),
				styles: vec!["text".into()],
				feed: Some(text.into()),
				..Default::default()
			}]
		};
		let local = crate::session::hosts::LOCAL;
		app.session
			.set_host_widgets(local, feed(r#"{"seq":1,"label":"One"}"#));
		settle(&mut app);
		let node = panel(&app).expect("mounted");
		assert_eq!(label(&app), "One");
		app.session
			.set_host_widgets(local, feed(r#"{"seq":2,"label":"Two"}"#));
		settle(&mut app);
		assert_eq!(panel(&app), Some(node), "a new text keeps the node");
		assert_eq!(label(&app), "Two");
		assert!(crate::plugins::widgets(&app).is_empty(), "the bar never offers a feed");
		let button = app.ui.query_all_in(node, "button").expect("parses")[0];
		app.ui.click(button);
		poll(&mut app);
		assert_eq!(label_of(&app, "seen"), "go:click", "the entry's event handler heard it");

		// A widget of the same id, listed first, does not stand in for it.
		let mut both = feed(r#"{"seq":3,"label":"Three"}"#);
		both.insert(0, tern_plugins::widget::HostWidget { feed: None, ..both[0].clone() });
		app.session.set_host_widgets(local, both);
		settle(&mut app);
		assert_eq!(label(&app), "Three");
		// A host that attaches again offers none until its widgets arrive.
		app.session.set_host_widgets(local, Vec::new());
		settle(&mut app);
		assert_eq!(label(&app), "Three");
	}

	#[test]
	fn a_window_entry_cannot_mount_a_pane_slot() {
		let (app, _dir) = window(
			r#"local tern = require("tern")
			local ok, err = pcall(tern.ui.mount, "panel", { slot = "pane.body", model = {} })
			assert(not ok and string.find(tostring(err), "not a window slot", 1, true))"#,
		);
		assert_eq!(panel(&app), None);
	}
}
