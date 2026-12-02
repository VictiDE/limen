//! `ext-workspace-v1` from the window manager's workspaces
//! (`limen_workspace_v1`, capability `workspaces`): bars' workspace buttons.
//!
//! limen keeps no workspaces of its own. The window manager describes each
//! of its workspaces with a `limen_workspace_v1`; what it sets in an update
//! takes effect at that update's `update_finish`, and clients are then told
//! everything that changed, with one `done`. One workspace group per output
//! of the layout (capabilities: none; `create_workspace` is not offered),
//! holding the workspaces the window manager set to that output.
//!
//! A client's `activate`, `deactivate`, `remove` and `assign` are kept until
//! its `commit`, then passed to the window manager (only those the
//! workspace's capabilities allow) as one-shot events, before the next
//! `update_start`, which they start. limen changes nothing by itself.
//!
//! Who may bind: not sandboxed clients (`security::may_see`): the list goes
//! with the windows' list (`toplevel_management`), and asking to show
//! another workspace acts on the whole desktop.
//!
//! Nothing is done per dispatch while no client holds a manager.

use limen_protocols::window_management::server::limen_workspace_v1::{self, LimenWorkspaceV1};
use smithay::{
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols::ext::workspace::v1::server::{
            ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1},
            ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1},
            ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::{ClientId, GlobalId},
            protocol::wl_output::WlOutput,
        },
    },
};

use crate::{Limen, protocol::wm::objects::ObjectData};

const VERSION: u32 = 1;

/// The most workspaces shown to clients.
pub const MAX_WORKSPACES: usize = 1024;
/// The most dimensions of a workspace's coordinates.
const MAX_DIMENSIONS: usize = 16;

/// What a workspace is, as the window manager set it.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Facts {
    name: String,
    coordinates: Vec<u32>,
    state: u32,
    capabilities: u32,
    output: Option<WeakOutput>,
}

/// A workspace of the window manager.
#[derive(Debug)]
struct Workspace {
    key: u64,
    session: u64,
    object: LimenWorkspaceV1,
    /// The id for clients (`ext_workspace_handle_v1.id`), empty for none.
    id: String,
    /// What clients see (set at `update_finish`), `None` before the first.
    current: Option<Facts>,
    /// What the requests since set.
    pending: Facts,
    /// Destroyed: gone at the next `update_finish`.
    destroyed: bool,
}

/// What a client asked of a workspace.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ask {
    Activate,
    Deactivate,
    Remove,
    /// Moved to this output's group.
    Assign(Output),
}

impl Ask {
    fn capability(&self) -> u32 {
        match self {
            Ask::Activate => 1,
            Ask::Deactivate => 2,
            Ask::Remove => 4,
            Ask::Assign(_) => 8,
        }
    }
}

#[derive(Debug)]
struct Manager {
    object: ExtWorkspaceManagerV1,
    client: Client,
    stopped: bool,
    groups: Vec<Group>,
    handles: Vec<Handle>,
    /// Requests until `commit`.
    asked: Vec<(u64, Ask)>,
}

#[derive(Debug)]
struct Group {
    output: WeakOutput,
    object: ExtWorkspaceGroupHandleV1,
    /// The client's `wl_output`s entered.
    entered: Vec<WlOutput>,
}

#[derive(Debug)]
struct Handle {
    key: u64,
    object: ExtWorkspaceHandleV1,
    sent: Facts,
    /// The output whose group holds it, as told.
    group: Option<WeakOutput>,
}

/// User data of a client's workspace handle: its workspace.
#[derive(Debug)]
pub struct HandleData(u64);

/// User data of a client's group: its output.
#[derive(Debug)]
pub struct GroupData(WeakOutput);

/// User data of the window manager's `limen_workspace_v1`.
#[derive(Debug)]
pub struct WorkspaceData {
    session: u64,
    key: u64,
}

/// The global, the window manager's workspaces and clients' managers.
#[derive(Debug)]
pub struct WorkspaceState {
    _global: GlobalId,
    workspaces: Vec<Workspace>,
    managers: Vec<Manager>,
    next_key: u64,
}

impl WorkspaceState {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            _global: dh.create_global::<Limen, ExtWorkspaceManagerV1, ()>(VERSION, ()),
            workspaces: Vec::new(),
            managers: Vec::new(),
            next_key: 1,
        }
    }

    /// The workspaces clients see, for the debug state: name, id, output,
    /// state bits and capabilities.
    pub fn json(&self) -> serde_json::Value {
        let list: Vec<serde_json::Value> = self
            .workspaces
            .iter()
            .filter_map(|w| {
                let f = w.current.as_ref()?;
                Some(serde_json::json!({
                    "name": f.name,
                    "id": w.id,
                    "output": f.output.as_ref().and_then(|o| o.upgrade()).map(|o| o.name()),
                    "coordinates": f.coordinates,
                    "state": f.state,
                    "capabilities": f.capabilities,
                }))
            })
            .collect();
        serde_json::json!({
            "workspaces": list,
            "clients": self.managers.iter().filter(|m| !m.stopped).count(),
        })
    }

    /// The window manager's object of workspace `key`, if it is live.
    pub(crate) fn object(&self, key: u64) -> Option<&LimenWorkspaceV1> {
        self.workspaces
            .iter()
            .find(|w| w.key == key && !w.destroyed)
            .map(|w| &w.object)
    }
}

/// `limen_workspace_v1.set_coordinates`' array: uint32 each, host order.
fn coordinates(bytes: &[u8]) -> Option<Vec<u32>> {
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    Some(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .take(MAX_DIMENSIONS)
            .map(|b| u32::from_ne_bytes(*b))
            .collect(),
    )
}

fn bits<T: Copy + Into<u32>>(value: WEnum<T>, all: u32) -> u32 {
    match value {
        WEnum::Value(v) => v.into() & all,
        WEnum::Unknown(v) => v & all,
    }
}

impl Limen {
    /// `limen_window_manager_v1.get_workspace`.
    pub(crate) fn wm_get_workspace(
        &mut self,
        session: u64,
        id: New<LimenWorkspaceV1>,
        workspace_id: String,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let key = self.workspaces.next_key;
        self.workspaces.next_key += 1;
        let live = self.wm.current(session).is_some();
        let object = data_init.init(
            id,
            WorkspaceData {
                session: if live { session } else { 0 },
                key,
            },
        );
        if !live {
            return;
        }
        let taken = !workspace_id.is_empty()
            && self
                .workspaces
                .workspaces
                .iter()
                .any(|w| !w.destroyed && w.id == workspace_id);
        if taken {
            tracing::debug!("workspace id {workspace_id:?} taken: the new workspace has none");
        }
        self.workspaces.workspaces.push(Workspace {
            key,
            session,
            object,
            id: if taken { String::new() } else { workspace_id },
            current: None,
            pending: Facts::default(),
            destroyed: false,
        });
    }

    /// The window manager finished an update: what its workspaces' requests
    /// set takes effect (clients hear it after this dispatch).
    pub(crate) fn workspaces_apply(&mut self, session: u64) {
        let state = &mut self.workspaces;
        state
            .workspaces
            .retain(|w| !(w.session == session && w.destroyed));
        for workspace in state.workspaces.iter_mut().filter(|w| w.session == session) {
            workspace.current = Some(workspace.pending.clone());
        }
    }

    /// The window manager went: its workspaces go with it.
    pub(crate) fn workspaces_session_ended(&mut self, session: u64) {
        self.workspaces.workspaces.retain(|w| w.session != session);
    }

    /// The workspaces clients are shown, with their facts, in the order
    /// the window manager made them.
    fn shown_workspaces(&self) -> Vec<(u64, String, Facts)> {
        let session = self.wm.session.as_ref().map(|s| s.id);
        self.workspaces
            .workspaces
            .iter()
            .filter(|w| Some(w.session) == session)
            .filter_map(|w| Some((w.key, w.id.clone(), w.current.clone()?)))
            .take(MAX_WORKSPACES)
            .collect()
    }

    /// Brings every client's manager in step: groups for the outputs,
    /// handles for the workspaces, what changed, then `done`. Called after
    /// every dispatch; returns at once while no client holds a manager.
    pub(crate) fn workspaces_sync(&mut self) {
        self.workspaces
            .managers
            .retain(|m| !m.stopped && m.object.is_alive());
        if self.workspaces.managers.is_empty() {
            return;
        }
        let dh = self.display_handle.clone();
        let outputs: Vec<Output> = self.scene.outputs().to_vec();
        let shown = self.shown_workspaces();
        for manager in &mut self.workspaces.managers {
            sync_manager(&dh, manager, &outputs, &shown);
        }
    }

    /// Requests a client committed: passed to the window manager.
    fn workspaces_commit(&mut self, asked: Vec<(u64, Ask)>) {
        let session = self.wm.session.as_ref().map(|s| s.id);
        for (key, ask) in asked {
            let Some(workspace) = self
                .workspaces
                .workspaces
                .iter()
                .find(|w| w.key == key && !w.destroyed && Some(w.session) == session)
            else {
                continue;
            };
            let allowed = workspace
                .current
                .as_ref()
                .is_some_and(|f| f.capabilities & ask.capability() != 0);
            if allowed {
                self.wm_workspace_request(key, ask);
            }
        }
    }
}

/// Whether `output` is `weak`'s output.
fn same(weak: &WeakOutput, output: &Output) -> bool {
    weak == output
}

fn sync_manager(
    dh: &DisplayHandle,
    manager: &mut Manager,
    outputs: &[Output],
    shown: &[(u64, String, Facts)],
) {
    let client = manager.client.clone();
    let mut changed = false;
    // New groups.
    for output in outputs {
        if manager.groups.iter().any(|g| same(&g.output, output)) {
            continue;
        }
        let Ok(object) = client.create_resource::<ExtWorkspaceGroupHandleV1, GroupData, Limen>(
            dh,
            VERSION,
            GroupData(output.downgrade()),
        ) else {
            continue;
        };
        manager.object.workspace_group(&object);
        object.capabilities(ext_workspace_group_handle_v1::GroupCapabilities::empty());
        manager.groups.push(Group {
            output: output.downgrade(),
            object,
            entered: Vec::new(),
        });
        changed = true;
    }
    // Each group's outputs: the client's wl_outputs of it, also ones it
    // bound since.
    for group in &mut manager.groups {
        let Some(output) = group.output.upgrade() else {
            continue;
        };
        if !outputs.contains(&output) {
            continue;
        }
        let now: Vec<WlOutput> = output.client_outputs(&client).collect();
        for wl in &now {
            if !group.entered.contains(wl) {
                group.object.output_enter(wl);
                changed = true;
            }
        }
        group.entered = now;
    }
    // New handles.
    for (key, id, facts) in shown {
        if manager.handles.iter().any(|h| h.key == *key) {
            continue;
        }
        let Ok(object) = client.create_resource::<ExtWorkspaceHandleV1, HandleData, Limen>(
            dh,
            VERSION,
            HandleData(*key),
        ) else {
            continue;
        };
        manager.object.workspace(&object);
        if !id.is_empty() {
            object.id(id.clone());
        }
        object.name(facts.name.clone());
        object.coordinates(coordinate_bytes(&facts.coordinates));
        object.state(ext_workspace_handle_v1::State::from_bits_truncate(
            facts.state,
        ));
        object.capabilities(
            ext_workspace_handle_v1::WorkspaceCapabilities::from_bits_truncate(facts.capabilities),
        );
        manager.handles.push(Handle {
            key: *key,
            object,
            sent: facts.clone(),
            group: None,
        });
        changed = true;
    }
    // Changes, and moves between groups.
    for (key, _, facts) in shown {
        let Some(handle) = manager.handles.iter_mut().find(|h| h.key == *key) else {
            continue;
        };
        let object = &handle.object;
        let old = &handle.sent;
        if old.name != facts.name {
            object.name(facts.name.clone());
            changed = true;
        }
        if old.coordinates != facts.coordinates {
            object.coordinates(coordinate_bytes(&facts.coordinates));
            changed = true;
        }
        if old.state != facts.state {
            object.state(ext_workspace_handle_v1::State::from_bits_truncate(
                facts.state,
            ));
            changed = true;
        }
        if old.capabilities != facts.capabilities {
            object.capabilities(
                ext_workspace_handle_v1::WorkspaceCapabilities::from_bits_truncate(
                    facts.capabilities,
                ),
            );
            changed = true;
        }
        handle.sent = facts.clone();
        // Its group: that of its output, while the output is in the layout.
        let wanted = facts
            .output
            .as_ref()
            .and_then(|o| o.upgrade())
            .filter(|o| outputs.contains(o));
        let told = handle.group.as_ref().and_then(|o| o.upgrade());
        if wanted != told {
            if let Some(old) = &told
                && let Some(group) = manager.groups.iter().find(|g| same(&g.output, old))
            {
                group.object.workspace_leave(&handle.object);
            }
            if let Some(new) = &wanted
                && let Some(group) = manager.groups.iter().find(|g| same(&g.output, new))
            {
                group.object.workspace_enter(&handle.object);
            }
            handle.group = wanted.map(|o| o.downgrade());
            changed = true;
        }
    }
    // Gone workspaces: out of their group, then removed.
    let groups = &manager.groups;
    manager.handles.retain(|handle| {
        if shown.iter().any(|(k, ..)| *k == handle.key) {
            return true;
        }
        if let Some(old) = handle.group.as_ref().and_then(|o| o.upgrade())
            && let Some(group) = groups.iter().find(|g| same(&g.output, &old))
        {
            group.object.workspace_leave(&handle.object);
        }
        handle.object.removed();
        changed = true;
        false
    });
    // Gone outputs: their workspaces leave first, then the group goes.
    let handles = &mut manager.handles;
    manager.groups.retain(|group| {
        let live = group.output.upgrade().is_some_and(|o| outputs.contains(&o));
        if live {
            return true;
        }
        for handle in handles.iter_mut() {
            if handle.group.as_ref() == Some(&group.output) {
                group.object.workspace_leave(&handle.object);
                handle.group = None;
            }
        }
        group.object.removed();
        changed = true;
        false
    });
    if changed {
        manager.object.done();
    }
}

fn coordinate_bytes(coordinates: &[u32]) -> Vec<u8> {
    coordinates.iter().flat_map(|c| c.to_ne_bytes()).collect()
}

impl GlobalDispatch<ExtWorkspaceManagerV1, ()> for Limen {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        client: &Client,
        resource: New<ExtWorkspaceManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let object = data_init.init(resource, ());
        state.workspaces.managers.push(Manager {
            object,
            client: client.clone(),
            stopped: false,
            groups: Vec::new(),
            handles: Vec::new(),
            asked: Vec::new(),
        });
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::security::may_see(&client, "ext_workspace_manager_v1")
    }
}

impl Dispatch<ExtWorkspaceManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &ExtWorkspaceManagerV1,
        request: ext_workspace_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let Some(manager) = state
            .workspaces
            .managers
            .iter_mut()
            .find(|m| &m.object == resource)
        else {
            return;
        };
        match request {
            ext_workspace_manager_v1::Request::Commit => {
                let asked = std::mem::take(&mut manager.asked);
                state.workspaces_commit(asked);
            }
            ext_workspace_manager_v1::Request::Stop => {
                if !manager.stopped {
                    manager.stopped = true;
                    resource.finished();
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &ExtWorkspaceManagerV1, _: &()) {
        state.workspaces.managers.retain(|m| &m.object != resource);
    }
}

impl Dispatch<ExtWorkspaceGroupHandleV1, GroupData> for Limen {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ExtWorkspaceGroupHandleV1,
        _: ext_workspace_group_handle_v1::Request,
        _: &GroupData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        // `create_workspace` is not offered (no capability); `destroy`
        // needs nothing.
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        resource: &ExtWorkspaceGroupHandleV1,
        _: &GroupData,
    ) {
        for manager in &mut state.workspaces.managers {
            manager.groups.retain(|g| &g.object != resource);
        }
    }
}

impl Dispatch<ExtWorkspaceHandleV1, HandleData> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &ExtWorkspaceHandleV1,
        request: ext_workspace_handle_v1::Request,
        data: &HandleData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use ext_workspace_handle_v1::Request;
        let ask = match request {
            Request::Activate => Ask::Activate,
            Request::Deactivate => Ask::Deactivate,
            Request::Remove => Ask::Remove,
            Request::Assign { workspace_group } => {
                let Some(output) = workspace_group
                    .data::<GroupData>()
                    .and_then(|d| d.0.upgrade())
                else {
                    return;
                };
                Ask::Assign(output)
            }
            _ => return,
        };
        let Some(manager) = state
            .workspaces
            .managers
            .iter_mut()
            .find(|m| m.handles.iter().any(|h| &h.object == resource))
        else {
            return;
        };
        if manager.asked.len() < MAX_WORKSPACES {
            manager.asked.push((data.0, ask));
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &ExtWorkspaceHandleV1, _: &HandleData) {
        for manager in &mut state.workspaces.managers {
            manager.handles.retain(|h| &h.object != resource);
        }
    }
}

impl Dispatch<LimenWorkspaceV1, WorkspaceData> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &LimenWorkspaceV1,
        request: limen_workspace_v1::Request,
        data: &WorkspaceData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use limen_workspace_v1::Request;
        let session = data.session;
        if let Request::Destroy = request {
            state.workspace_destroyed(session, data.key);
            return;
        }
        if !state.wm_check_update(session) {
            return;
        }
        let output = match &request {
            Request::SetOutput {
                output: Some(output),
            } => {
                let found = output.data::<ObjectData>().and_then(|d| {
                    state
                        .wm
                        .current(session)
                        .and_then(|s| s.output_by_id(d.id.0))
                });
                Some(found.map(|o| o.downgrade()))
            }
            Request::SetOutput { output: None } => Some(None),
            _ => None,
        };
        let Some(workspace) = state
            .workspaces
            .workspaces
            .iter_mut()
            .find(|w| w.key == data.key && w.session == session && !w.destroyed)
        else {
            return;
        };
        let pending = &mut workspace.pending;
        match request {
            Request::SetName { name } => pending.name = name,
            Request::SetCoordinates { coordinates: c } => {
                if let Some(c) = coordinates(&c) {
                    pending.coordinates = c;
                }
            }
            Request::SetState { state: s } => pending.state = bits(s, 7),
            Request::SetCapabilities { capabilities } => {
                pending.capabilities = bits(capabilities, 15)
            }
            Request::SetOutput { .. } => pending.output = output.flatten(),
            _ => {}
        }
        state.wm_note_request(session);
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &LimenWorkspaceV1, data: &WorkspaceData) {
        state.workspace_destroyed(data.session, data.key);
    }
}

impl Limen {
    /// The window manager destroyed workspace `key`: gone at its update's
    /// end, or now outside an update.
    fn workspace_destroyed(&mut self, session: u64, key: u64) {
        let in_update = self.wm.current(session).is_some() && self.wm.in_update();
        if in_update {
            if let Some(w) = self.workspaces.workspaces.iter_mut().find(|w| w.key == key) {
                w.destroyed = true;
            }
        } else {
            self.workspaces.workspaces.retain(|w| w.key != key);
        }
    }
}
