//! Clavier sous Linux : le bureau garde pour lui ses raccourcis (touche Windows, Alt+Tab, Alt+F4,
//! Impr. écran, verrouillage…) avant qu'ils n'arrivent à la fenêtre. Une session qui envoie les
//! touches spéciales les lui demande :
//! - sous Wayland, par le protocole d'inhibition des raccourcis, actif tant que sa fenêtre a le
//!   focus (le bureau peut demander une fois l'autorisation) ;
//! - sous X11, en prenant le clavier tant qu'elle a le focus (en réessayant tant que le bureau le
//!   tient encore) ; un clic hors de la fenêtre le rend au bureau, qui ne peut pas ouvrir ses
//!   menus (vue des activités, liste des fenêtres…) sans lui, même à la souris : il les ouvre au
//!   clic suivant.
//!
//! La couche des fenêtres ne donne pas la surface Wayland d'une fenêtre de session : un second
//! clavier, ouvert sur la même connexion, apprend par son évènement d'entrée la surface qui a le
//! focus.
//!
//! Le module donne aussi le caractère d'une touche selon la disposition du clavier (`keysym`),
//! que la fenêtre ne donne pas toujours avec Ctrl ou Alt, et les touches appuyées (`held`), qui
//! distinguent le pavé numérique, confondu par la fenêtre avec les autres touches : la description
//! du clavier et les touches viennent de ce second clavier sous Wayland, du serveur X sous X11.

use std::ffi::c_void;
use std::io::Read;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use raw_window_handle::{DisplayHandle, HandleError, RawDisplayHandle};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as Manager;
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::{
    self as inhibitor, ZwpKeyboardShortcutsInhibitorV1 as Inhibitor,
};
use x11_dl::xlib;
use xkbcommon_dl::{xkb_context_flags, xkb_keymap, xkb_keymap_compile_flags, xkb_keymap_format, xkbcommon_option};

/// Disposition du clavier, pour `keysym`.
enum Layout {
    X11 {
        xlib: Arc<xlib::Xlib>,
        display: *mut xlib::Display,
    },
    Wayland {
        keymap: *mut xkb_keymap,
        /// Disposition active (le bureau peut en proposer plusieurs).
        group: u32,
    },
}

/// Disposition partagée avec la fenêtre des sessions.
struct Shared(Option<Layout>);

// SAFETY : les pointeurs ne servent que depuis le thread de l'interface, qui les a créés.
unsafe impl Send for Shared {}

static LAYOUT: Mutex<Shared> = Mutex::new(Shared(None));

fn layout() -> MutexGuard<'static, Shared> {
    LAYOUT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Code de touche X (sous X11 comme dans les descriptions de clavier de Wayland) : code PC + 8.
const KEYCODE_OFFSET: u16 = 8;

/// Clavier principal du serveur X.
const XKB_USE_CORE_KBD: u32 = 0x0100;

/// Keysym de la touche à la position `scancode` (code PC), Maj comprise, sans Ctrl ni Alt, selon
/// la disposition du clavier de ce PC (`None` : disposition inconnue).
pub fn keysym(scancode: u16, shift: bool) -> Option<u32> {
    let keycode = scancode + KEYCODE_OFFSET;
    let level = u32::from(shift);
    let keysym = match &layout().0 {
        Some(Layout::X11 { xlib, display }) => {
            // SAFETY : connexion de la couche des fenêtres, depuis le même thread qu'elle.
            unsafe {
                let mut state: xlib::_XkbStateRec = std::mem::zeroed();
                (xlib.XkbGetState)(*display, XKB_USE_CORE_KBD, &mut state);
                (xlib.XkbKeycodeToKeysym)(*display, keycode as u8, state.group.into(), level as i32) as u32
            }
        }
        Some(Layout::Wayland { keymap, group }) => {
            let xkb = xkbcommon_option()?;
            let mut syms = std::ptr::null();
            // SAFETY : description valable jusqu'à son remplacement, qui passe par le même verrou.
            let n =
                unsafe { (xkb.xkb_keymap_key_get_syms_by_level)(*keymap, keycode.into(), *group, level, &mut syms) };
            if n < 1 {
                return None;
            }
            // SAFETY : `n` keysyms à cette adresse.
            unsafe { *syms }
        }
        None => return None,
    };
    (keysym != 0).then_some(keysym)
}

/// Touches appuyées sous Wayland (codes PC), d'après le second clavier : `tapped` garde aussi
/// celles déjà relâchées depuis la dernière lecture des évènements (touche brève).
struct Held {
    down: Vec<u32>,
    tapped: Vec<u32>,
}

static HELD: Mutex<Held> = Mutex::new(Held {
    down: Vec::new(),
    tapped: Vec::new(),
});

fn held_keys() -> MutexGuard<'static, Held> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// La touche à la position `scancode` (code PC) est appuyée, ou l'a été depuis la dernière lecture
/// des évènements (`Grab::events`).
pub fn held(scancode: u16) -> bool {
    if let Some(Layout::X11 { xlib, display }) = &layout().0 {
        let keycode = usize::from(scancode + KEYCODE_OFFSET);
        let mut keys = [0; 32];
        // SAFETY : connexion de la couche des fenêtres, depuis le même thread qu'elle ; 32 octets.
        unsafe { (xlib.XQueryKeymap)(*display, keys.as_mut_ptr()) };
        return keys[keycode / 8] as u8 & (1 << (keycode % 8)) != 0;
    }
    let held = held_keys();
    let scancode = u32::from(scancode);
    held.down.contains(&scancode) || held.tapped.contains(&scancode)
}

/// Raccourcis du bureau, pour une session (affiché dans ses informations).
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Shortcuts {
    /// Ni Wayland avec le protocole d'inhibition, ni X11.
    #[default]
    Unsupported,
    /// Pas demandés : touches spéciales désactivées, session qui n'envoie pas le clavier (lecture
    /// seule, menu ouvert…), sans le focus, ou rendus au bureau par un clic hors de la fenêtre
    /// (X11).
    NotRequested,
    /// Demandés, jamais accordés : autorisation attendue ou refusée (Wayland), clavier encore tenu
    /// par le bureau (X11).
    Pending,
    /// Pris : ils partent au serveur.
    Taken,
    /// Accordés puis rendus au bureau, qui les traite de nouveau.
    Returned,
}

pub enum Grab {
    Wayland(Box<Wayland>),
    X11(Box<X11>),
    Unsupported,
}

impl Grab {
    /// `display` : connexion de la couche des fenêtres, ouverte toute la durée du programme.
    pub fn new(display: Result<DisplayHandle<'_>, HandleError>) -> Self {
        let grab = match display.map(|d| d.as_raw()) {
            Ok(RawDisplayHandle::Wayland(h)) => Wayland::new(h.display).map(|w| Grab::Wayland(Box::new(w))),
            Ok(RawDisplayHandle::Xlib(h)) => h.display.and_then(X11::new).map(|x| Grab::X11(Box::new(x))),
            _ => None,
        };
        grab.unwrap_or(Grab::Unsupported)
    }

    /// Lit les évènements du second clavier (Wayland) déjà reçus par la couche des fenêtres :
    /// focus, état des inhibiteurs, disposition, touches appuyées. À faire avant que les sessions
    /// ne traitent les touches.
    pub fn events(&mut self) {
        if let Grab::Wayland(w) = self {
            held_keys().tapped.clear();
            let _ = w.queue.dispatch_pending(&mut w.focus);
        }
    }

    /// `focused` : session qui a le focus et envoie les touches spéciales ; `hovered` : la souris
    /// est sur sa fenêtre (X11 : un clic hors d'elle rend les raccourcis au bureau) ; `sending` :
    /// toutes celles qui les envoient (les autres rendent ses raccourcis au bureau). Renvoie le
    /// délai après lequel revenir : nouvelle tentative si le bureau les a refusés pour l'instant,
    /// surveillance des clics hors de la fenêtre.
    pub fn update(&mut self, focused: Option<u64>, hovered: bool, sending: &[u64]) -> Option<Duration> {
        match self {
            Grab::Wayland(w) => {
                w.update(focused, sending);
                None
            }
            Grab::X11(x) => x.update(focused, hovered),
            Grab::Unsupported => None,
        }
    }

    pub fn status(&self, id: u64) -> Shortcuts {
        match self {
            Grab::Wayland(w) => w.status(id),
            Grab::X11(x) if x.grabbed == Some(id) => Shortcuts::Taken,
            Grab::X11(x) if x.wanted == Some(id) && !x.released => Shortcuts::Pending,
            Grab::X11(_) => Shortcuts::NotRequested,
            Grab::Unsupported => Shortcuts::Unsupported,
        }
    }
}

pub struct Wayland {
    conn: Connection,
    queue: EventQueue<Focus>,
    focus: Focus,
    seat: WlSeat,
    /// Absent : le bureau ne connaît pas l'inhibition des raccourcis.
    manager: Option<Manager>,
    /// Session, sa surface et l'inhibiteur posé dessus (un seul par surface).
    inhibitors: Vec<(u64, WlSurface, Inhibitor)>,
    _keyboard: WlKeyboard,
}

/// État d'un inhibiteur, donné par le bureau.
#[derive(Default)]
struct State {
    active: AtomicBool,
    /// Actif au moins une fois : le bureau (ou l'utilisateur) l'a autorisé.
    granted: AtomicBool,
}

/// Surface qui a le focus du clavier.
struct Focus(Option<WlSurface>);

impl Wayland {
    fn new(display: NonNull<c_void>) -> Option<Self> {
        // SAFETY : connexion de la couche des fenêtres, valable toute la durée du programme.
        let backend = unsafe { wayland_backend::client::Backend::from_foreign_display(display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        let (globals, queue) = registry_queue_init::<Focus>(&conn).ok()?;
        let handle = queue.handle();
        let seat: WlSeat = globals.bind(&handle, 1..=1, ()).ok()?;
        let manager = globals.bind(&handle, 1..=1, ()).ok();
        let keyboard = seat.get_keyboard(&handle, ());
        Some(Wayland {
            conn,
            queue,
            focus: Focus(None),
            seat,
            manager,
            inhibitors: Vec::new(),
            _keyboard: keyboard,
        })
    }

    fn update(&mut self, focused: Option<u64>, sending: &[u64]) {
        self.inhibitors.retain(|(id, _, inhibitor)| {
            let keep = sending.contains(id);
            if !keep {
                inhibitor.destroy();
            }
            keep
        });
        if let Some(manager) = &self.manager
            && let Some(id) = focused
            && let Some(surface) = &self.focus.0
            && !self.inhibitors.iter().any(|(i, s, _)| *i == id || s == surface)
        {
            let handle = self.queue.handle();
            let inhibitor = manager.inhibit_shortcuts(surface, &self.seat, &handle, State::default());
            self.inhibitors.push((id, surface.clone(), inhibitor));
        }
        let _ = self.conn.flush();
    }

    fn status(&self, id: u64) -> Shortcuts {
        if self.manager.is_none() {
            return Shortcuts::Unsupported;
        }
        let inhibitor = self
            .inhibitors
            .iter()
            .find(|(i, ..)| *i == id)
            .map(|(.., inhibitor)| inhibitor);
        match inhibitor.and_then(|i| i.data::<State>()) {
            None => Shortcuts::NotRequested,
            Some(s) if s.active.load(Ordering::Relaxed) => Shortcuts::Taken,
            Some(s) if s.granted.load(Ordering::Relaxed) => Shortcuts::Returned,
            Some(_) => Shortcuts::Pending,
        }
    }
}

impl Dispatch<Inhibitor, State> for Focus {
    fn event(
        _: &mut Self,
        _: &Inhibitor,
        event: inhibitor::Event,
        state: &State,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let active = matches!(event, inhibitor::Event::Active);
        state.active.store(active, Ordering::Relaxed);
        if active {
            state.granted.store(true, Ordering::Relaxed);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Focus {
    fn event(
        focus: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => focus.0 = Some(surface),
            wl_keyboard::Event::Leave { .. } => {
                focus.0 = None;
                held_keys().down.clear();
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(state),
                ..
            } => {
                let mut held = held_keys();
                if state == wl_keyboard::KeyState::Pressed {
                    held.down.push(key);
                    held.tapped.push(key);
                } else {
                    held.down.retain(|k| *k != key);
                }
            }
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => set_keymap(fd, size),
            wl_keyboard::Event::Modifiers { group, .. } => {
                if let Some(Layout::Wayland { group: active, .. }) = &mut layout().0 {
                    *active = group;
                }
            }
            _ => {}
        }
    }
}

/// Description du clavier envoyée par le bureau (texte terminé par un zéro).
fn set_keymap(fd: std::os::fd::OwnedFd, size: u32) {
    let Some(xkb) = xkbcommon_option() else { return };
    let mut text = Vec::new();
    if std::fs::File::from(fd)
        .take(size.into())
        .read_to_end(&mut text)
        .is_err()
    {
        return;
    }
    if text.last() != Some(&0) {
        text.push(0);
    }
    // SAFETY : texte terminé par un zéro ; la description garde son contexte.
    unsafe {
        let context = (xkb.xkb_context_new)(xkb_context_flags::XKB_CONTEXT_NO_FLAGS);
        if context.is_null() {
            return;
        }
        let keymap = (xkb.xkb_keymap_new_from_string)(
            context,
            text.as_ptr().cast(),
            xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
            xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
        );
        (xkb.xkb_context_unref)(context);
        if keymap.is_null() {
            return;
        }
        if let Some(Layout::Wayland { keymap: old, .. }) = layout().0.replace(Layout::Wayland { keymap, group: 0 }) {
            (xkb.xkb_keymap_unref)(old);
        }
    }
}

/// Objets sans évènement utile ici.
macro_rules! ignore_events {
    ($($object:ty, $data:ty);*) => {$(
        impl Dispatch<$object, $data> for Focus {
            fn event(_: &mut Self, _: &$object, _: <$object as Proxy>::Event, _: &$data, _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
ignore_events!(WlRegistry, GlobalListContents; WlSeat, (); Manager, ());

pub struct X11 {
    xlib: Arc<xlib::Xlib>,
    display: *mut xlib::Display,
    /// Session qui a le focus et demande le clavier.
    wanted: Option<u64>,
    /// Session pour laquelle le clavier est pris.
    grabbed: Option<u64>,
    /// Clavier rendu au bureau après un clic hors de la fenêtre, jusqu'au retour de la souris.
    released: bool,
    /// Dernière tentative pour la session demandeuse.
    tried: Option<Instant>,
}

/// Intervalle des tentatives : le clavier peut être encore tenu par le bureau quand la session
/// reçoit le focus (sélecteur de fenêtres de `Alt+Tab` jusqu'au relâchement d'`Alt`).
const RETRY: Duration = Duration::from_millis(200);

/// Intervalle de surveillance des boutons de la souris quand elle est hors de la fenêtre.
const WATCH: Duration = Duration::from_millis(30);

impl X11 {
    fn new(display: NonNull<c_void>) -> Option<Self> {
        let xlib = Arc::new(xlib::Xlib::open().ok()?);
        let display = display.as_ptr().cast();
        layout().0 = Some(Layout::X11 {
            xlib: xlib.clone(),
            display,
        });
        Some(X11 {
            xlib,
            display,
            wanted: None,
            grabbed: None,
            released: false,
            tried: None,
        })
    }

    /// Prend le clavier pour la fenêtre qui a le focus (une session), ou le rend. Le bureau qui en
    /// est privé ne peut plus ouvrir ses menus (vue des activités, liste des fenêtres…), même à la
    /// souris : un clic hors de la fenêtre le lui rend, trop tard pour ce clic, jusqu'au retour de
    /// la souris sur la fenêtre (`hovered`). Renvoie le délai avant la tentative suivante, si
    /// celle-ci a échoué, ou avant de surveiller de nouveau les boutons de la souris.
    fn update(&mut self, focused: Option<u64>, hovered: bool) -> Option<Duration> {
        // SAFETY : connexion de la couche des fenêtres, utilisée depuis le même thread qu'elle.
        unsafe {
            if focused != self.wanted {
                self.wanted = focused;
                self.tried = None;
                self.released = false;
                self.ungrab();
            }
            let id = focused?;
            if hovered {
                self.released = false;
            } else if self.grabbed.is_some() && self.button_pressed() {
                self.released = true;
                self.ungrab();
            }
            if self.released {
                return None;
            }
            if self.grabbed.is_some() {
                return (!hovered).then_some(WATCH);
            }
            if self.tried.is_none_or(|t| t.elapsed() >= RETRY) {
                self.tried = Some(Instant::now());
                let (mut window, mut revert) = (0, 0);
                (self.xlib.XGetInputFocus)(self.display, &mut window, &mut revert);
                // 0 et 1 : aucune fenêtre, ou celle sous la souris.
                if window > 1
                    && (self.xlib.XGrabKeyboard)(
                        self.display,
                        window,
                        xlib::True,
                        xlib::GrabModeAsync,
                        xlib::GrabModeAsync,
                        xlib::CurrentTime,
                    ) == xlib::GrabSuccess
                {
                    self.grabbed = Some(id);
                    (self.xlib.XFlush)(self.display);
                    return (!hovered).then_some(WATCH);
                }
            }
            Some(RETRY)
        }
    }

    /// SAFETY : depuis le thread de la couche des fenêtres.
    unsafe fn ungrab(&mut self) {
        if self.grabbed.take().is_some() {
            // SAFETY : voir la fonction.
            unsafe {
                (self.xlib.XUngrabKeyboard)(self.display, xlib::CurrentTime);
                (self.xlib.XFlush)(self.display);
            }
        }
    }

    /// Un bouton de la souris est appuyé (où qu'elle soit).
    ///
    /// SAFETY : depuis le thread de la couche des fenêtres.
    unsafe fn button_pressed(&self) -> bool {
        let (mut root, mut child, mut mask) = (0, 0, 0);
        let (mut x, mut y, mut wx, mut wy) = (0, 0, 0, 0);
        // SAFETY : voir la fonction.
        unsafe {
            let window = (self.xlib.XDefaultRootWindow)(self.display);
            (self.xlib.XQueryPointer)(
                self.display,
                window,
                &mut root,
                &mut child,
                &mut x,
                &mut y,
                &mut wx,
                &mut wy,
                &mut mask,
            );
        }
        let buttons = xlib::Button1Mask | xlib::Button2Mask | xlib::Button3Mask;
        mask & buttons != 0
    }
}
