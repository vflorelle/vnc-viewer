//! Clavier sous Windows : les touches arrivent par la fenêtre (comme sous Linux), mais Windows en
//! garde certaines pour lui avant qu'elles n'y arrivent, et la fenêtre en ignore d'autres. Un
//! crochet bas niveau (WH_KEYBOARD_LL) les prend pour la session qui a le focus et les envoie au
//! serveur : Alt+F4, Menu et Pause toujours, et selon les réglages la touche Windows (avec toute
//! touche appuyée en même temps, comme Win+L), Impr. écran, Alt+Tab, Alt+Échap, Ctrl+Échap, le
//! volume, les touches multimédia. Il prend aussi Maj+Suppr, Ctrl+Inser et Maj+Inser, que la
//! fenêtre changerait en commandes du presse-papiers, et les touches de caractère et du pavé
//! numérique tapées avec Ctrl ou Alt, dont la fenêtre ne donne pas assez (voir `character`).
//!
//! Le crochet a son propre thread et sa boucle de messages : Windows retire sans prévenir un
//! crochet qui tarde à répondre, ce qui arriverait sur le thread de l'interface pendant qu'il
//! dessine.
//!
//! Windows n'appelle pas un tel crochet pour les touches destinées à une fenêtre du programme si
//! celui-ci est inscrit à l'entrée brute (« raw input ») du clavier, ce que fait la couche des
//! fenêtres : l'inscription est retirée à l'installation du crochet.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, ToUnicodeEx, VIRTUAL_KEY, VK_DELETE, VK_ESCAPE, VK_F4, VK_INSERT, VK_LCONTROL, VK_LMENU,
    VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::Input::{RAWINPUTDEVICE, RIDEV_REMOVE, RegisterRawInputDevices};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HC_ACTION,
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, SetWindowsHookExW, TranslateMessage, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_SYSKEYDOWN,
};

use crate::config::Settings;
use crate::keys::{self, Group};
use crate::session::Keys;

/// Session qui reçoit le clavier (celle dont la fenêtre a le focus), et ce qu'elle prend à Windows.
#[derive(Clone)]
pub struct Target {
    /// Identifiant de la session (pour reconnaître un changement de session).
    pub id: u64,
    pub keys: Keys,
    pub settings: Settings,
}

struct Hook {
    target: Option<Target>,
    /// Touches appuyées envoyées au serveur, avec le keysym à relâcher.
    pressed: HashMap<u16, u32>,
    /// Ctrl, Alt et Maj appuyées (touches virtuelles gauche et droite).
    modifiers: HashSet<u16>,
}

static HOOK: LazyLock<Mutex<Hook>> = LazyLock::new(|| {
    Mutex::new(Hook {
        target: None,
        pressed: HashMap::new(),
        modifiers: HashSet::new(),
    })
});

static INSTALLED: AtomicBool = AtomicBool::new(false);

fn hook() -> MutexGuard<'static, Hook> {
    HOOK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Installe le crochet dans son thread (attend au plus une seconde qu'il soit en place).
pub fn install() {
    // La couche des fenêtres inscrit le programme à l'entrée brute du clavier, dont il n'a pas
    // besoin (les touches arrivent aussi par les messages des fenêtres) ; tant que cette
    // inscription existe, Windows n'appelle pas le crochet quand une fenêtre du programme a le
    // focus. Elle est retirée (la souris reste inscrite).
    let keyboard = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x06,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    };
    // SAFETY : tableau d'une structure, de la taille annoncée.
    let _ = unsafe { RegisterRawInputDevices(&[keyboard], size_of::<RAWINPUTDEVICE>() as u32) };
    let (done, installed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // SAFETY : procédure valable toute la durée du programme ; le crochet est retiré par
        // Windows à la fin du processus. La boucle de messages fait appeler le crochet.
        unsafe {
            let module = GetModuleHandleW(None).ok();
            let ok = SetWindowsHookExW(WH_KEYBOARD_LL, Some(procedure), module.map(Into::into), 0).is_ok();
            let _ = done.send(ok);
            if !ok {
                return;
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });
    let ok = installed.recv_timeout(Duration::from_secs(1)).unwrap_or(false);
    INSTALLED.store(ok, Ordering::Relaxed);
}

/// Le crochet est en place.
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Relaxed)
}

/// Session qui reçoit le clavier (`None` : aucune) ; les touches restées appuyées pour la
/// précédente y sont relâchées. L'interface la tient à jour d'après le focus des fenêtres :
/// quand une session le perd (Alt+Tab laissé à Windows…), elle n'est plus désignée.
pub fn set_target(target: Option<Target>) {
    let mut hook = hook();
    if hook.target.as_ref().map(|t| t.id) != target.as_ref().map(|t| t.id) {
        let pressed = std::mem::take(&mut hook.pressed);
        if let Some(previous) = &hook.target {
            for keysym in pressed.into_values() {
                previous.keys.key(false, keysym);
            }
        }
        hook.modifiers.clear();
    }
    hook.target = target;
}

unsafe extern "system" fn procedure(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY : pour WH_KEYBOARD_LL, lparam pointe sur un KBDLLHOOKSTRUCT.
        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        if hook().key(event, down) {
            return LRESULT(1);
        }
    }
    // SAFETY : transmission normale au crochet suivant.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

impl Hook {
    /// `true` : touche prise (envoyée au serveur, cachée à Windows et à la fenêtre).
    fn key(&mut self, event: &KBDLLHOOKSTRUCT, down: bool) -> bool {
        let Some(target) = self.target.clone() else {
            return false;
        };
        let vk = event.vkCode as u16;
        if [VK_LCONTROL, VK_RCONTROL, VK_LMENU, VK_RMENU, VK_LSHIFT, VK_RSHIFT]
            .iter()
            .any(|m| m.0 == vk)
        {
            // Touches de modification : suivies, et laissées à la fenêtre qui les envoie.
            if down {
                self.modifiers.insert(vk);
            } else {
                self.modifiers.remove(&vk);
            }
            return false;
        }
        let sender = &target.keys;
        if !down {
            return match self.pressed.remove(&vk) {
                Some(keysym) => {
                    sender.key(false, keysym);
                    true
                }
                None => false,
            };
        }
        let held = |left: VIRTUAL_KEY, right: VIRTUAL_KEY| {
            self.modifiers.contains(&left.0) || self.modifiers.contains(&right.0)
        };
        let ctrl = held(VK_LCONTROL, VK_RCONTROL);
        let alt = held(VK_LMENU, VK_RMENU);
        let shift = held(VK_LSHIFT, VK_RSHIFT);
        // Touche Windows prise : les touches appuyées avec elle (Win+L, Win+flèche…) le sont aussi,
        // sans quoi Windows ferait le raccourci ici.
        let with_super = self.pressed.contains_key(&VK_LWIN.0) || self.pressed.contains_key(&VK_RWIN.0);
        // Raccourci avec Ctrl ou Alt, mais pas AltGr (Ctrl et Alt de droite pour Windows), qui
        // sert à taper des caractères (« @ », « € »…) laissés à la fenêtre.
        let command = (ctrl || alt) && !self.modifiers.contains(&VK_RMENU.0);
        let numpad = (0x60..=0x6f).contains(&vk);
        let extended = event.flags.0 & LLKHF_EXTENDED.0 != 0;
        let typed = (with_super || command)
            .then(|| character(vk, event.scanCode, shift))
            .flatten();
        let Some(keysym) = keys::virtual_key(vk, extended).or(typed) else {
            return false;
        };
        // Combinaisons que Windows garde pour lui : touches spéciales, comme la touche Windows.
        let combination = (alt && (vk == VK_TAB.0 || vk == VK_ESCAPE.0)) || (ctrl && vk == VK_ESCAPE.0);
        let group = if combination {
            Some(Group::Special)
        } else {
            keys::group(keysym)
        };
        // Alt+F4, les touches que la fenêtre ne transmet pas (Menu, Pause) ou qu'elle change en
        // commandes du presse-papiers, celles appuyées avec la touche Windows prise, les raccourcis
        // sur une touche de caractère ou du pavé numérique, et selon les réglages les touches
        // spéciales, de volume et multimédia.
        let take = (alt && vk == VK_F4.0)
            || keysym == keys::MENU
            || keysym == keys::PAUSE
            || ((ctrl || shift) && (vk == VK_INSERT.0 || vk == VK_DELETE.0))
            || with_super
            || (command && (typed.is_some() || numpad))
            || group.is_some_and(|g| target.settings.sends(g));
        if !take {
            return false;
        }
        // La fenêtre envoie les touches de modification à son rythme : elles partent ici aussi,
        // avant la touche (un second « appuyé » est sans effet).
        for (held, modifier) in [(ctrl, keys::CONTROL_L), (alt, keys::ALT_L), (shift, keys::SHIFT_L)] {
            if held {
                sender.key(true, modifier);
            }
        }
        sender.key(true, keysym);
        self.pressed.insert(vk, keysym);
        true
    }
}

/// Touche de caractère : ce qu'elle produit avec Maj s'il y a lieu, sans Ctrl ni Alt, selon la
/// disposition de la fenêtre au premier plan (celle de la session), comme le veut le protocole
/// (voir `keys::printable`). Sur un clavier AZERTY, Ctrl+1 part donc en Ctrl+« & », comme la
/// touche le tape, et non en Ctrl+« 1 », qui demanderait Maj au serveur. La fenêtre ne donne pas
/// le caractère d'une telle touche, faute de nom pour lui.
fn character(vk: u16, scancode: u32, shift: bool) -> Option<u32> {
    let mut state = [0u8; 256];
    if shift {
        state[usize::from(VK_SHIFT.0)] = 0x80;
    }
    let mut text = [0u16; 4];
    // SAFETY : traduction sans effet sur l'état du clavier (drapeau 4 : les touches mortes en cours
    // restent intactes) ; une touche morte renvoie un nombre négatif et son caractère.
    let n = unsafe {
        let layout = GetKeyboardLayout(GetWindowThreadProcessId(GetForegroundWindow(), None));
        ToUnicodeEx(u32::from(vk), scancode, &state, &mut text, 4, Some(layout))
    };
    if n == 0 {
        return None;
    }
    let c = char::decode_utf16([text[0]]).next()?.ok()?;
    (!c.is_control()).then(|| keys::char_keysym(c))
}
