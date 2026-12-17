use tokscale_core::ClientId;

pub struct ClientUi {
    pub hotkey: char,
}

pub const CLIENT_UI: [ClientUi; ClientId::COUNT] = [
    ClientUi { hotkey: '1' },
    ClientUi { hotkey: '2' },
    ClientUi { hotkey: '3' },
    ClientUi { hotkey: '4' },
    ClientUi { hotkey: '5' },
    ClientUi { hotkey: '6' },
    ClientUi { hotkey: '7' },
    ClientUi { hotkey: '8' },
    ClientUi { hotkey: '9' },
    ClientUi { hotkey: '0' },
    ClientUi { hotkey: 'w' },
    ClientUi { hotkey: 'r' },
    ClientUi { hotkey: 'k' },
    ClientUi { hotkey: 'x' },
    ClientUi { hotkey: 'l' },
    ClientUi { hotkey: 'h' },
    ClientUi { hotkey: 'e' },
    ClientUi { hotkey: 'c' },
    ClientUi { hotkey: 'o' },
    ClientUi { hotkey: 'b' },
    ClientUi { hotkey: 'a' },
    ClientUi { hotkey: 'z' },
    ClientUi { hotkey: 'i' },
    ClientUi { hotkey: 'y' },
    ClientUi { hotkey: 'v' },
    ClientUi { hotkey: 'n' },
    ClientUi { hotkey: 'g' },
    ClientUi { hotkey: 'u' },
    ClientUi { hotkey: 'j' },
    ClientUi { hotkey: 'd' },
    ClientUi { hotkey: 'm' },
    ClientUi { hotkey: 'f' },
    ClientUi { hotkey: 'p' },
    ClientUi { hotkey: 'q' },
    ClientUi { hotkey: 'O' },
    ClientUi { hotkey: 'C' },
    ClientUi { hotkey: 'B' },
    ClientUi { hotkey: 'D' },
    ClientUi { hotkey: 'E' },
    ClientUi { hotkey: 'S' },
    ClientUi { hotkey: 'A' },
    ClientUi { hotkey: 'K' },
    ClientUi { hotkey: 'R' },
    ClientUi { hotkey: 'P' },
    ClientUi { hotkey: 'F' },
    ClientUi { hotkey: 'G' },
    ClientUi { hotkey: 't' },
    ClientUi { hotkey: 'M' },
    // Fx: `s` is the global "sources" picker binding; `X` mirrors the fX
    // mnemonic (lowercase `x` belongs to Mux).
    ClientUi { hotkey: 'X' },
    // Oh My Pi: every case of `o`, `m` and `p` is already taken (OpenCode /
    // OpenClaw, MiMo Code / Mcode, Pi / Prime Agent), and `s` is the global
    // "sources" picker binding, so `Y` stands in for the Y in "oh mY pi".
    ClientUi { hotkey: 'Y' },
    // LM Studio: uppercase `L` stays mnemonic while lowercase `l` belongs to Kilo.
    ClientUi { hotkey: 'L' },
    // Unsloth: uppercase `U` stays mnemonic while lowercase `u` belongs to Grok Build.
    ClientUi { hotkey: 'U' },
    // Hindsight: uppercase 'H' stays mnemonic while lowercase 'h' belongs to Crush.
    ClientUi { hotkey: 'H' },
    // Xiaomi MiMo AI desktop: uppercase 'W' stays free; lowercase letters for
    // "MiMo"/"desktop" are already taken by MiMo Code / Crush / Mux.
    ClientUi { hotkey: 'W' },
    // Muse: both cases of `m` are taken (MiMo Code / Mcode), `u` belongs to
    // Grok Build, `s` is the global "sources" picker binding and `e` belongs
    // to Hermes, so `N` takes the next free letter.
    ClientUi { hotkey: 'N' },
    // Antigravity IDE Extensions: uppercase `I` keeps the extension distinct
    // from the existing lowercase `i` hotkey for Kiro.
    ClientUi { hotkey: 'I' },
    ClientUi { hotkey: 'V' },
    // Mistral Vibe: both cases of `v` are taken (Warp holds lowercase, Aside
    // uppercase) and `m`/`M`, `i`/`I` are too, so `T` takes the next free
    // letter from "misTral".
    ClientUi { hotkey: 'T' },
    ClientUi { hotkey: 'J' },
    // BB: both cases of `b` are taken (`b` and `B`), `s` is the global
    // "sources" picker binding, so `Z` takes the next available slot.
    ClientUi { hotkey: 'Z' },
    // Qoder: uppercase `Q` stays mnemonic while lowercase `q` belongs to ZCode.
    ClientUi { hotkey: 'Q' },
    // Capy: every letter in both cases and every digit is taken (`s` is the
    // global "sources" picker binding), so the first punctuation slot is used.
    ClientUi { hotkey: '!' },
    ClientUi { hotkey: '@' },
    ClientUi { hotkey: '"' }, // Empryo
    ClientUi { hotkey: '#' }, // Devin Cloud
    ClientUi { hotkey: '$' }, // Factory Cloud
];

pub fn display_name(client: ClientId) -> &'static str {
    client.display_name()
}

/// Display a canonical source ID, including aliases without their own ClientId.
pub(crate) fn source_display_name(client: &str) -> Option<&'static str> {
    match client {
        "9router" => Some("9Router"),
        tokscale_core::sessions::claudecode::FIDARYN_CODE_CLIENT_ID => Some("FIDARYN Code"),
        "synthetic" => Some("Synthetic"),
        _ => ClientId::from_str(client).map(display_name),
    }
}

/// Compact label for constrained TUI columns. Product-facing surfaces should
/// use [`display_name`] so the canonical registry label is preserved.
pub fn compact_display_name(client: ClientId) -> &'static str {
    match client {
        ClientId::Senpi => "Senpi",
        // "DeepSeek Harness" (16 cells) overflows the 15-cell Client column.
        ClientId::Dsh => "DeepSeek",
        ClientId::AntigravityExtension => "Antigravity Ext",
        _ => display_name(client),
    }
}

pub fn hotkey(client: ClientId) -> char {
    CLIENT_UI[client as usize].hotkey
}

pub fn from_hotkey(key: char) -> Option<ClientId> {
    CLIENT_UI.iter().enumerate().find_map(|(i, ui)| {
        if ui.hotkey == key {
            ClientId::ALL.get(i).copied()
        } else {
            None
        }
    })
}
