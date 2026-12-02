//! `zwp_linux_dmabuf_v1` and `wp_linux_drm_syncobj_manager_v1`.
//!
//! The dmabuf global (version 5, with default feedback) is created only
//! when the renderer can import dmabufs ([`crate::render::dmabuf`]): the
//! feedback's main device and its one tranche are the render node of the
//! Vulkan device, and its format table is what that device can import. On
//! a device without a DRM node (lavapipe) there is no global, and clients
//! use wl_shm.
//!
//! A buffer is imported when the client creates it: a failure answers
//! `failed` to `create`, and `create_immed` gets the protocol error
//! `invalid_wl_buffer`; a plane count that does not fit the modifier is
//! `incomplete`.
//!
//! # Synchronisation
//!
//! A commit with a dmabuf waits (a smithay commit blocker; the surface keeps
//! showing its previous buffer) until the buffer is ready:
//!
//! - with `linux-drm-syncobj-v1`, until the acquire point is signalled
//!   (an eventfd on the timeline, `DRM_IOCTL_SYNCOBJ_EVENTFD`);
//! - otherwise until the dmabuf's implicit fences are signalled: `poll` on
//!   the dmabuf fd for reading waits for its writers, which is what
//!   `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` with `DMA_BUF_SYNC_READ` would hand out.
//!   A driver that attaches no fences to its dmabufs makes this return at
//!   once.
//!
//! The release side is the same for both: the client gets the buffer back
//! (`wl_buffer.release`, and the release point signalled) only when the GPU
//! has finished every frame that may have read it (`render::import::Retirement`).
//!
//! The syncobj global exists when dmabufs do and the render node supports
//! `DRM_IOCTL_SYNCOBJ_EVENTFD`; see `docs/architecture.md` for what is
//! left of explicit sync (GPU-side waits instead of CPU-side ones).

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use smithay::{
    backend::{
        allocator::{Buffer as _, dmabuf::Dmabuf},
        drm::DrmDeviceFd,
    },
    delegate_dmabuf, delegate_drm_syncobj,
    reexports::{
        calloop::{Interest, RegistrationToken},
        wayland_server::{
            DisplayHandle, Resource, backend::ClientId, protocol::wl_surface::WlSurface,
        },
    },
    utils::DeviceFd,
    wayland::{
        compositor::{
            BufferAssignment, SurfaceAttributes, add_blocker, add_destruction_hook,
            add_pre_commit_hook, with_states,
        },
        dmabuf::{
            DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
            get_dmabuf,
        },
        drm_syncobj::{
            DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState, supports_syncobj_eventfd,
        },
    },
};

use super::limits;
use crate::{Limen, render::import::ImportError, state::ClientState};

/// The dmabuf and syncobj globals, if they exist.
#[derive(Debug, Default)]
pub struct DmabufGlobals {
    pub dmabuf: Option<DmabufGlobal>,
    pub syncobj: Option<DrmSyncobjState>,
}

impl Limen {
    /// Creates the globals the renderer can serve. `explicit_sync: false`
    /// leaves `wp_linux_drm_syncobj_manager_v1` out.
    pub(crate) fn create_dmabuf_globals(&mut self, explicit_sync: bool) {
        let Some(importer) = &self.renderer.dmabuf else {
            return;
        };
        let support = &importer.support;
        let feedback =
            match DmabufFeedbackBuilder::new(support.main_device, support.feedback_formats())
                .build()
            {
                Ok(feedback) => feedback,
                Err(err) => {
                    tracing::warn!("cannot build the dmabuf feedback: {err}");
                    return;
                }
            };
        let global = self
            .dmabuf_state
            .create_global_with_default_feedback::<Self>(&self.display_handle, &feedback);
        self.dmabuf.dmabuf = Some(global);

        if !explicit_sync {
            return;
        }
        match open_render_node(&support.render_node) {
            Ok(device) if supports_syncobj_eventfd(&device) => {
                // The clients' buffers signal their release points through
                // it when they go, also when the display goes at exit.
                self.keep_until_display_gone
                    .borrow_mut()
                    .push(device.clone());
                self.dmabuf.syncobj =
                    Some(DrmSyncobjState::new::<Self>(&self.display_handle, device));
                tracing::info!("explicit sync (linux-drm-syncobj-v1) available");
            }
            Ok(_) => tracing::info!("no explicit sync: the render node has no syncobj eventfd"),
            Err(err) => tracing::warn!(
                "no explicit sync: cannot open {}: {err}",
                support.render_node.display()
            ),
        }
    }
}

/// Opens the render node for syncobj ioctls. smithay's `DrmDeviceFd::new`
/// tries to become DRM master on whatever it is given and warns ("Unable to
/// become drm master, assuming unprivileged mode") when that fails, which on
/// a render node it always does: no master exists there and none is needed.
/// That one warning is silenced; nothing else happens in that call.
pub(crate) fn open_render_node(path: &std::path::Path) -> std::io::Result<DrmDeviceFd> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let fd = DeviceFd::from(std::os::fd::OwnedFd::from(file));
    let device =
        tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
            DrmDeviceFd::new(fd)
        });
    tracing::debug!(node = %path.display(), "render node opened for explicit sync");
    Ok(device)
}

impl DmabufHandler for Limen {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        // At most `MAX_DMABUFS` live ones per client: beyond, the import
        // fails as the protocol allows (`failed`, or `invalid_wl_buffer`
        // for `create_immed`).
        let client = notifier.client();
        if let Some(counts) = client.as_ref().and_then(limits::of)
            && counts.dmabufs.load(Ordering::Relaxed) >= limits::MAX_DMABUFS
        {
            tracing::warn!(
                client = ?client.as_ref().map(|c| c.id()),
                "a client went beyond limen's limits: more than {} dmabufs",
                limits::MAX_DMABUFS
            );
            notifier.failed();
            return;
        }
        match self.renderer.import_dmabuf(&dmabuf) {
            Ok(()) => match notifier.successful::<Self>() {
                Ok(buffer) => {
                    if let Some(client) = &client
                        && let Some(counts) = limits::of(client)
                    {
                        counts.dmabufs.fetch_add(1, Ordering::Relaxed);
                        self.limits.dmabuf_owners.insert(buffer.id(), client.id());
                    }
                }
                Err(_) => tracing::debug!("the client of a dmabuf went away"),
            },
            Err(err) => {
                tracing::warn!(
                    format = ?dmabuf.format().code,
                    modifier = format_args!("{:#x}", u64::from(dmabuf.format().modifier)),
                    "cannot import a dmabuf: {err}"
                );
                match err {
                    ImportError::Dmabuf(e) if e.is_incomplete() => notifier.incomplete(),
                    _ => notifier.failed(),
                }
            }
        }
    }
}

impl DrmSyncobjHandler for Limen {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.dmabuf.syncobj.as_mut()
    }
}

/// Whether the latest commit of a surface that waits for its buffer has
/// become ready: set when its acquire point or fences signal. Kept in the
/// surface's data map by the dmabuf pre-commit hook, which runs before the
/// window manager's hooks (it is added when the surface is created), so
/// those see the flag of the same commit.
#[derive(Debug, Default)]
struct PendingReadiness(Mutex<Option<Arc<AtomicBool>>>);

/// The readiness of the commit being made on `surface`, if it waits for its
/// buffer; `None` if it does not wait (no dmabuf, or already signalled).
pub(crate) fn commit_readiness(surface: &WlSurface) -> Option<Arc<AtomicBool>> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<PendingReadiness>()
            .and_then(|r| r.0.lock().unwrap().clone())
    })
}

fn set_commit_readiness(surface: &WlSurface, ready: Option<Arc<AtomicBool>>) {
    with_states(surface, |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(PendingReadiness::default);
        *states
            .data_map
            .get::<PendingReadiness>()
            .unwrap()
            .0
            .lock()
            .unwrap() = ready;
    });
}

/// The waits of a surface's commits for their buffers: event sources (an
/// eventfd or a dmabuf fd each) that end when the buffer is ready. They go
/// with the surface, and there are at most [`MAX_WAITS`] (a
/// wait for an acquire point that is never signalled stayed in the loop,
/// with its fd, for good).
#[derive(Debug, Default)]
struct PendingWaits(Mutex<Vec<(u64, RegistrationToken)>>);

/// Commits of one surface that may wait for their buffers at once. A
/// commit beyond that is not held back: its client gets its own unready
/// pixels, and cannot pile up fds in the compositor.
pub const MAX_WAITS: usize = 8;

static NEXT_WAIT: AtomicU64 = AtomicU64::new(1);

/// The commits of one surface that smithay keeps queued behind buffers
/// that are not ready: it applies a surface's commits in order, so every
/// commit after one that waits stays queued until that wait ends, and the
/// ones after it until theirs do (finding: a client committing behind an
/// acquire point it never signals grew the queue without end). Counted per
/// client against [`limits::MAX_HELD_COMMITS`].
#[derive(Debug, Default)]
pub(crate) struct HeldQueue {
    /// From the oldest wait that has not ended: each wait's id, whether it
    /// ended, and how many commits came after it (before the next wait).
    waits: std::collections::VecDeque<(u64, bool, usize)>,
}

impl HeldQueue {
    /// A commit is made: true if it queues behind a wait.
    pub(crate) fn commit(&mut self) -> bool {
        match self.waits.back_mut() {
            Some((_, _, behind)) => {
                *behind += 1;
                true
            }
            None => false,
        }
    }

    /// The commit just made waits for its buffer (wait `id`).
    pub(crate) fn wait(&mut self, id: u64) {
        self.waits.push_back((id, false, 0));
    }

    /// Wait `id` ended. Returns how many queued commits apply now: those
    /// behind every wait that ended from the oldest on.
    pub(crate) fn ended(&mut self, id: u64) -> usize {
        if let Some(wait) = self.waits.iter_mut().find(|w| w.0 == id) {
            wait.1 = true;
        }
        let mut applied = 0;
        while self.waits.front().is_some_and(|w| w.1) {
            applied += self.waits.pop_front().map_or(0, |w| w.2);
        }
        applied
    }

    /// The surface went: every queued commit with it. Returns how many.
    pub(crate) fn clear(&mut self) -> usize {
        self.waits.drain(..).map(|w| w.2).sum()
    }
}

type HeldCommits = Mutex<HeldQueue>;

fn held_queue<R>(surface: &WlSurface, f: impl FnOnce(&mut HeldQueue) -> R) -> R {
    with_states(surface, |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(HeldCommits::default);
        f(&mut states
            .data_map
            .get::<HeldCommits>()
            .unwrap()
            .lock()
            .unwrap())
    })
}

/// `held` queued commits of a client applied or gone.
fn release_held_commits(dh: &DisplayHandle, client: Option<ClientId>, held: usize) {
    if held == 0 {
        return;
    }
    if let Some(client) = client {
        limits::with_id(dh, client, |counts| {
            let _ = counts
                .held_commits
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    Some(n.saturating_sub(held))
                });
        });
    }
}

fn waits_of(surface: &WlSurface) -> usize {
    with_states(surface, |states| {
        states
            .data_map
            .get::<PendingWaits>()
            .map_or(0, |w| w.0.lock().unwrap().len())
    })
}

fn set_wait(surface: &WlSurface, id: u64, token: Option<RegistrationToken>) {
    with_states(surface, |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(PendingWaits::default);
        let mut waits = states
            .data_map
            .get::<PendingWaits>()
            .unwrap()
            .0
            .lock()
            .unwrap();
        match token {
            Some(token) => waits.push((id, token)),
            None => waits.retain(|(w, _)| *w != id),
        }
    });
}

/// Holds a commit that attaches a dmabuf until the buffer is ready to be
/// read: its acquire point, or its implicit fences (see the module docs).
/// When the wait ends, the window manager's holds that wait for this commit
/// are looked at again (`Limen::wm_commit_ready`).
pub(crate) fn add_dmabuf_pre_commit_hook(surface: &WlSurface) {
    // Waits still pending when the surface goes are removed with it (their
    // fds closed, the client they hold let go).
    let client_id = surface.client().map(|c| c.id());
    add_destruction_hook::<Limen, _>(surface, move |state, surface| {
        let waits = with_states(surface, |states| {
            states
                .data_map
                .get::<PendingWaits>()
                .map(|w| std::mem::take(&mut *w.0.lock().unwrap()))
                .unwrap_or_default()
        });
        for (_, token) in waits {
            crate::state::remove_source_later(&state.loop_handle, token);
        }
        let held = held_queue(surface, HeldQueue::clear);
        release_held_commits(&state.display_handle, client_id.clone(), held);
    });
    add_pre_commit_hook::<Limen, _>(surface, |state, _dh, surface| {
        set_commit_readiness(surface, None);
        // A commit while an earlier one waits for its buffer queues behind
        // it (smithay applies a surface's commits in order).
        if held_queue(surface, HeldQueue::commit)
            && let Some(client) = surface.client()
            && let Some(counts) = limits::of(&client)
            && !limits::take(
                &state.display_handle,
                &client,
                &counts.held_commits,
                limits::MAX_HELD_COMMITS,
                "commits queued behind buffers that are not ready",
            )
        {
            return;
        }
        let (dmabuf, acquire) = with_states(surface, |states| {
            let acquire = states
                .cached_state
                .get::<DrmSyncobjCachedState>()
                .pending()
                .acquire_point
                .clone();
            let dmabuf = match states
                .cached_state
                .get::<SurfaceAttributes>()
                .pending()
                .buffer
                .as_ref()
            {
                Some(BufferAssignment::NewBuffer(buffer)) => get_dmabuf(buffer).ok().cloned(),
                _ => None,
            };
            (dmabuf, acquire)
        });
        let Some(dmabuf) = dmabuf else {
            return;
        };
        let Some(client) = surface.client() else {
            return;
        };
        if waits_of(surface) >= MAX_WAITS {
            tracing::debug!(
                surface = ?surface.id(),
                "{MAX_WAITS} commits wait for their buffers already; not holding this one"
            );
            return;
        }
        let ready = Arc::new(AtomicBool::new(false));
        let flag = ready.clone();
        let id = NEXT_WAIT.fetch_add(1, Ordering::Relaxed);
        let weak = surface.downgrade();
        let cleared = move |state: &mut Limen| {
            // The source removes itself after it fires.
            if let Ok(surface) = weak.upgrade() {
                set_wait(&surface, id, None);
                let applied = held_queue(&surface, |q| q.ended(id));
                release_held_commits(&state.display_handle, Some(client.id()), applied);
            }
            flag.store(true, Ordering::Release);
            let dh = state.display_handle.clone();
            if let Some(data) = client.get_data::<ClientState>() {
                data.compositor_state.blocker_cleared(state, &dh);
            }
            state.wm_commit_ready();
        };
        if let Some(acquire) = acquire {
            match acquire.generate_blocker() {
                Ok((blocker, source)) => {
                    let inserted = state.loop_handle.insert_source(source, move |_, _, state| {
                        crate::wakes::woke("dmabuf-cleared");
                        cleared(state);
                        Ok(())
                    });
                    match inserted {
                        Ok(token) => {
                            set_wait(surface, id, Some(token));
                            held_queue(surface, |q| q.wait(id));
                            add_blocker(surface, blocker);
                            set_commit_readiness(surface, Some(ready));
                        }
                        Err(err) => tracing::warn!("cannot wait for an acquire point: {err}"),
                    }
                }
                Err(err) => tracing::warn!("cannot wait for an acquire point: {err}"),
            }
            return;
        }
        // Already signalled (or no fences at all): nothing to wait for.
        if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ) {
            let inserted = state.loop_handle.insert_source(source, move |_, _, state| {
                crate::wakes::woke("dmabuf-cleared");
                cleared(state);
                Ok(())
            });
            match inserted {
                Ok(token) => {
                    set_wait(surface, id, Some(token));
                    held_queue(surface, |q| q.wait(id));
                    add_blocker(surface, blocker);
                    set_commit_readiness(surface, Some(ready));
                }
                Err(err) => tracing::warn!("cannot wait for a dmabuf's fences: {err}"),
            }
        }
    });
}

delegate_dmabuf!(Limen);
delegate_drm_syncobj!(Limen);

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::HeldQueue;

    /// What smithay keeps queued behind waits, as waits end in and out of
    /// order; a client that pipelines (commits before its last frame is
    /// ready) never piles up.
    #[test]
    fn commits_queued_behind_waits_are_counted_until_they_apply() {
        let mut q = HeldQueue::default();
        assert!(!q.commit(), "nothing waits: nothing queues");
        q.wait(1);
        assert!(q.commit());
        assert!(q.commit());
        q.wait(2); // the second of those waits too
        assert!(q.commit());
        // The newer wait ends first: everything still queues behind 1.
        assert_eq!(q.ended(2), 0);
        assert!(q.commit());
        // Then the oldest: all four queued commits apply.
        assert_eq!(q.ended(1), 4);
        assert!(!q.commit());
        // A pipelining client: every commit waits, each ends a frame later.
        let mut queued = 0;
        for frame in 10..1000u64 {
            if q.commit() {
                queued += 1;
            }
            q.wait(frame);
            if frame > 10 {
                queued -= q.ended(frame - 1);
            }
            assert!(queued <= 1, "frame {frame}: {queued} queued");
        }
        // A surface that goes takes what is queued with it.
        assert!(q.commit());
        assert_eq!(q.clear(), queued + 1);
    }

    use tracing_subscriber::{Layer, layer::SubscriberExt};

    /// Counts warnings and errors.
    struct Warnings(Arc<AtomicUsize>);

    impl<S: tracing::Subscriber> Layer<S> for Warnings {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() <= tracing::Level::WARN {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn render_node() -> Option<std::path::PathBuf> {
        let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
            .ok()?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().contains("renderD"))
            .collect();
        nodes.sort();
        nodes.into_iter().next()
    }

    #[test]
    fn opening_the_render_node_does_not_warn() {
        let Some(node) = render_node() else {
            eprintln!("skipping: no render node");
            return;
        };
        let warnings = |f: &dyn Fn()| {
            let count = Arc::new(AtomicUsize::new(0));
            let subscriber = tracing_subscriber::registry().with(Warnings(Arc::clone(&count)));
            tracing::subscriber::with_default(subscriber, f);
            count.load(Ordering::Relaxed)
        };
        // smithay's own call warns about master on a render node...
        let plain = warnings(&|| {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&node)
                .unwrap();
            let fd = smithay::utils::DeviceFd::from(std::os::fd::OwnedFd::from(file));
            drop(smithay::backend::drm::DrmDeviceFd::new(fd));
        });
        assert_eq!(plain, 1, "smithay no longer warns; the wrapper can go");
        // ...limen's does not.
        let ours = warnings(&|| drop(super::open_render_node(&node).unwrap()));
        assert_eq!(ours, 0);
    }
}
