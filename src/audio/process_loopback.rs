use crate::audio::resample::{PacketTimingFlags, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_HZ};
use crate::capture::{Capabilities, CapabilityProbeStatus};
use crate::detect::rules::normalize_exe_key;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Máximo de raízes distintas de processo monitoradas por fonte (`Jogo` ou `Discord`, seção 6.3).
pub const MAX_ROOTS_PER_SOURCE: usize = 4;
/// Build mínima do Windows com suporte a `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` (Windows 11 / Server 2022).
/// Windows 10 22H2 (19045) fica abaixo desse mínimo e degrada para modo reduzido (vídeo + microfone).
pub const WINDOWS_PROCESS_LOOPBACK_MIN_BUILD: u32 = 20_348;

/// Identificação de uma fonte lógica de captura de áudio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioSourceKind {
    Game,
    Discord,
    Microphone,
}

/// Modo operacional de captura de áudio resolvido a partir de `Capabilities` reais do sistema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AudioCaptureMode {
    /// Windows build >= 20348 com Application Loopback por PID validado: Jogo + Discord + Microfone.
    FullThreeSources,
    /// Windows 10 build < 20348 ou Application Loopback indisponível: apenas vídeo + microfone.
    /// Nunca simula isolamento usando loopback global do sistema (`eRender`).
    ReducedVideoAndMicOnly { reason: String },
}

impl AudioCaptureMode {
    pub fn supports_process_loopback(&self) -> bool {
        matches!(self, Self::FullThreeSources)
    }
}

/// Resolve o modo real de captura de áudio a partir de `Capabilities`.
///
/// Regra obrigatória (seção 1 e 6.3): quando `windows_build_number < 20348` ou a sonda
/// `process_audio_loopback` não está `Available`, opera em `ReducedVideoAndMicOnly` sem jamais
/// recorrer ao mix global do dispositivo de saída.
pub fn resolve_audio_capture_mode(caps: &Capabilities) -> AudioCaptureMode {
    if let Some(build) = caps.windows_build_number {
        if build < WINDOWS_PROCESS_LOOPBACK_MIN_BUILD {
            return AudioCaptureMode::ReducedVideoAndMicOnly {
                reason: format!(
                    "Windows build {build} < {WINDOWS_PROCESS_LOOPBACK_MIN_BUILD}: Application Loopback por PID indisponível; operando em modo reduzido (vídeo + microfone) sem loopback global."
                ),
            };
        }
    }

    match &caps.process_audio_loopback {
        CapabilityProbeStatus::Available => AudioCaptureMode::FullThreeSources,
        CapabilityProbeStatus::Reduced { reason } | CapabilityProbeStatus::Unavailable { reason } => {
            AudioCaptureMode::ReducedVideoAndMicOnly {
                reason: reason.clone(),
            }
        }
    }
}

/// Identidade forte de processo em execução `(PID, creation_time_100ns)` para impedir que um PID
/// reciclado pelo Windows herde captura ou histórico de árvore (seções 5 e 6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProcessKey {
    pub pid: u32,
    pub creation_time_100ns: u64,
}

/// Registro instantâneo de um processo vivo usado pelo supervisor de árvores de áudio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSnapshotEntry {
    pub key: ProcessKey,
    pub parent_pid: u32,
    pub exe_key: String,
}

/// Formato PCM bruto entregue por um cliente WASAPI (`WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub channels: u16,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub block_align: u16,
    pub is_float: bool,
}

impl PcmFormat {
    pub const fn stereo_f32_48k() -> Self {
        Self {
            channels: AUDIO_CHANNELS as u16,
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            bits_per_sample: 32,
            block_align: (AUDIO_CHANNELS as u16) * 4,
            is_float: true,
        }
    }
}

/// Evento entregue por um worker de captura WASAPI (Process Loopback ou Microfone).
#[derive(Debug, Clone)]
pub enum CapturedAudioEvent {
    Packet {
        frames_stereo: Vec<[f32; AUDIO_CHANNELS]>,
        sample_rate: u32,
        device_position: u64,
        qpc_100ns: Option<i64>,
        flags: PacketTimingFlags,
    },
    /// `GetNextPacketSize() == 0`: cliente ocioso por silêncio ou sub-processo inativo.
    Idle,
    /// Dispositivo invalidado ou encerramento do processo-alvo; worker encerrará/reconectará.
    StreamLost { reason: String },
}

/// Decodifica um pacote PCM bruto WASAPI (f32, i16, i24, i32, u8; mono, estéreo ou surround 5.1+)
/// em quadros estéreo `f32` normalizados, sanitizando `NaN`/`Inf`.
pub fn decode_pcm_packet_to_stereo_f32(
    raw: &[u8],
    num_frames: usize,
    fmt: &PcmFormat,
    out: &mut Vec<[f32; AUDIO_CHANNELS]>,
) {
    out.clear();
    if num_frames == 0 || fmt.channels == 0 || fmt.block_align == 0 {
        return;
    }

    let block_align = usize::from(fmt.block_align);
    let max_safe_frames = (raw.len() / block_align).min(num_frames);
    out.reserve(max_safe_frames);

    let channels = usize::from(fmt.channels);
    for frame_idx in 0..max_safe_frames {
        let base = frame_idx * block_align;
        let frame = &raw[base..base + block_align];
        let l0 = decode_channel_sample_f32(frame, 0, fmt);
        let (mut l, mut r) = if channels == 1 {
            (l0, l0)
        } else {
            (l0, decode_channel_sample_f32(frame, 1, fmt))
        };

        if channels >= 6 {
            let center = decode_channel_sample_f32(frame, 2, fmt) * 0.707_106_77;
            let sl = decode_channel_sample_f32(frame, 4, fmt) * 0.5;
            let sr = decode_channel_sample_f32(frame, 5, fmt) * 0.5;
            l = (l + center + sl).clamp(-1.0, 1.0);
            r = (r + center + sr).clamp(-1.0, 1.0);
        }

        out.push([l, r]);
    }
}

fn decode_channel_sample_f32(frame: &[u8], ch: usize, fmt: &PcmFormat) -> f32 {
    let bytes_per_sample = (usize::from(fmt.bits_per_sample) / 8).max(1);
    let off = ch.saturating_mul(bytes_per_sample);
    if off + bytes_per_sample > frame.len() {
        return 0.0;
    }
    let slice = &frame[off..off + bytes_per_sample];

    if fmt.is_float && fmt.bits_per_sample == 32 {
        let v = f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
        if v.is_finite() { v } else { 0.0 }
    } else if !fmt.is_float && fmt.bits_per_sample == 16 {
        let raw = i16::from_le_bytes([slice[0], slice[1]]);
        f32::from(raw) / 32_768.0
    } else if !fmt.is_float && fmt.bits_per_sample == 24 {
        let b0 = i32::from(slice[0]);
        let b1 = i32::from(slice[1]) << 8;
        let b2 = i32::from(slice[2] as i8) << 16;
        ((b0 | b1 | b2) as f32) / 8_388_608.0
    } else if !fmt.is_float && fmt.bits_per_sample == 32 {
        let raw = i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
        (raw as f32) / 2_147_483_648.0
    } else if !fmt.is_float && fmt.bits_per_sample == 8 {
        (f32::from(slice[0]) - 128.0) / 128.0
    } else {
        0.0
    }
}

/// Percorre ancestrais de um PID no mapa `pid -> parent_pid` (com guarda contra ciclos).
pub fn collect_ancestor_pids(pid: u32, parent_of: &HashMap<u32, u32>) -> Vec<u32> {
    let mut ancestors = Vec::new();
    let mut cur = pid;
    for _ in 0..32 {
        let Some(&parent) = parent_of.get(&cur) else {
            break;
        };
        if parent == 0 || parent == cur || ancestors.contains(&parent) {
            break;
        }
        ancestors.push(parent);
        cur = parent;
    }
    ancestors
}

/// Coleta todas as raízes e descendentes alcançáveis a partir de `root_pids`.
pub fn collect_descendant_pids(
    root_pids: &[u32],
    parent_of: &HashMap<u32, u32>,
) -> HashSet<u32> {
    let mut children_of: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, &parent) in parent_of {
        if pid != 0 && parent != 0 && pid != parent {
            children_of.entry(parent).or_default().push(pid);
        }
    }

    let mut visited = HashSet::new();
    let mut stack = Vec::new();
    for &root in root_pids {
        if root != 0 && visited.insert(root) {
            stack.push(root);
        }
    }

    while let Some(cur) = stack.pop() {
        if let Some(children) = children_of.get(&cur) {
            for &child in children {
                if visited.insert(child) {
                    stack.push(child);
                }
            }
        }
    }

    visited
}

/// Remove descendentes redundantes mantendo apenas as raízes de árvore distintas, evitando
/// duplicar captura de áudio quando `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` já inclui
/// a subárvore inteira de um ancestral.
pub fn deduplicate_process_tree_roots(
    pids: &HashSet<u32>,
    parent_of: &HashMap<u32, u32>,
) -> Vec<u32> {
    let mut roots = Vec::new();
    for &pid in pids {
        if pid == 0 {
            continue;
        }
        let mut cur = pid;
        let mut has_selected_ancestor = false;
        let mut seen = HashSet::new();
        seen.insert(cur);
        for _ in 0..32 {
            let Some(&parent) = parent_of.get(&cur) else {
                break;
            };
            if parent == 0 || !seen.insert(parent) {
                break;
            }
            if pids.contains(&parent) {
                has_selected_ancestor = true;
                break;
            }
            cur = parent;
        }
        if !has_selected_ancestor {
            roots.push(pid);
        }
    }
    roots.sort_unstable();
    roots
}

#[derive(Debug, Clone)]
struct ConfirmedMember {
    exe_key: String,
    original_parent_key: Option<ProcessKey>,
}

/// Plano determinístico produzido a cada reconciliação do `ProcessTreeSupervisor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcilePlan {
    pub source: AudioSourceKind,
    /// Raízes distintas ativas (limitadas a `MAX_ROOTS_PER_SOURCE = 4`).
    pub active_roots: Vec<ProcessKey>,
    /// Novos clientes WASAPI a ativar.
    pub to_start: Vec<ProcessKey>,
    /// Clientes removidos/encerrados cujas filas devem ser descartadas antes de somar os novos.
    pub to_stop: Vec<ProcessKey>,
    /// Todos os PIDs cobertos pelas árvores ativas desta fonte (usado na detecção de sobreposição).
    pub covered_pids: HashSet<u32>,
    /// Quantidade de raízes excedentes além do limite de 4 (gera aviso na UI/logs).
    pub excess_roots_truncated: usize,
    /// Quantidade de irmãos órfãos preservados após saída do launcher original.
    pub orphaned_siblings_retained: usize,
}

/// Supervisor por fonte (`Jogo` ou `Discord`) que mantém o mapa `(PID, criação) -> histórico`,
/// deduplica subárvores, preserva irmãos órfãos quando um launcher sai (sem anexar processos
/// arbitrários de mesmo nome) e impõe o limite de 4 raízes por fonte (seção 6.3).
#[derive(Debug, Clone)]
pub struct ProcessTreeSupervisor {
    source: AudioSourceKind,
    max_roots: usize,
    confirmed_members: HashMap<ProcessKey, ConfirmedMember>,
    active_roots: Vec<ProcessKey>,
}

impl ProcessTreeSupervisor {
    pub fn new(source: AudioSourceKind) -> Self {
        Self {
            source,
            max_roots: MAX_ROOTS_PER_SOURCE,
            confirmed_members: HashMap::new(),
            active_roots: Vec::new(),
        }
    }

    pub fn source(&self) -> AudioSourceKind {
        self.source
    }

    pub fn active_roots(&self) -> &[ProcessKey] {
        &self.active_roots
    }

    /// Limpa histórico e raízes ativas ao encerrar a sessão ou trocar de geração de jogo.
    pub fn reset(&mut self) {
        self.confirmed_members.clear();
        self.active_roots.clear();
    }

    /// Reconcilia as raízes da fonte a partir do snapshot vivo de processos e das raízes-âncora
    /// (ex.: PID do jogo em foco / launcher inicial, ou PIDs do Discord detectados).
    pub fn reconcile(
        &mut self,
        snapshot: &[ProcessSnapshotEntry],
        anchor_roots: &[ProcessKey],
    ) -> ReconcilePlan {
        let mut by_pid: HashMap<u32, &ProcessSnapshotEntry> = HashMap::with_capacity(snapshot.len());
        let mut by_key: HashMap<ProcessKey, &ProcessSnapshotEntry> =
            HashMap::with_capacity(snapshot.len());

        for entry in snapshot {
            if entry.key.pid != 0 {
                by_pid.insert(entry.key.pid, entry);
                by_key.insert(entry.key, entry);
            }
        }

        // Constrói `parent_of` apenas quando o processo-pai tem creation_time <= filho, impedindo
        // que um PID reciclado pelo Windows sequestre a ancestralidade de um processo órfão.
        let mut parent_of: HashMap<u32, u32> = HashMap::with_capacity(snapshot.len());
        for entry in snapshot {
            if entry.key.pid != 0 && entry.parent_pid != 0 {
                let valid_parent = match by_pid.get(&entry.parent_pid) {
                    Some(parent) => parent.key.creation_time_100ns <= entry.key.creation_time_100ns,
                    None => false,
                };
                if valid_parent {
                    parent_of.insert(entry.key.pid, entry.parent_pid);
                }
            }
        }

        // 1. Sementes vivas vindas das âncoras explícitas (validando PID + creation_time_100ns).
        let mut seed_pids: Vec<u32> = Vec::new();
        for anchor in anchor_roots {
            if let Some(entry) = by_key.get(anchor) {
                seed_pids.push(entry.key.pid);
            }
        }

        // 2. Preserva membros anteriormente confirmados que continuam vivos com a MESMA identidade
        //    `(PID, creation_time_100ns)` e executável confirmado, mesmo que o launcher/pai tenha
        //    saído (irmãos órfãos). Nunca anexa processos novos não relacionados de mesmo nome.
        let mut orphaned_siblings_retained = 0usize;
        let live_confirmed: Vec<ProcessKey> = self
            .confirmed_members
            .iter()
            .filter_map(|(key, member)| {
                let live = by_key.get(key)?;
                let live_exe = normalize_exe_key(&live.exe_key);
                if live_exe != member.exe_key {
                    return None;
                }
                let parent_exited = member
                    .original_parent_key
                    .map(|pk| !by_key.contains_key(&pk))
                    .unwrap_or(false);
                if parent_exited {
                    orphaned_siblings_retained = orphaned_siblings_retained.saturating_add(1);
                }
                Some(*key)
            })
            .collect();

        for key in &live_confirmed {
            if !seed_pids.contains(&key.pid) {
                seed_pids.push(key.pid);
            }
        }

        // 3. Expande toda a descendência viva a partir das sementes confirmadas.
        let candidate_pids = collect_descendant_pids(&seed_pids, &parent_of);

        // 4. Atualiza o histórico de membros confirmados: remove mortos e registra novos descendentes.
        self.confirmed_members
            .retain(|key, _| by_key.contains_key(key));
        for &pid in &candidate_pids {
            if let Some(entry) = by_pid.get(&pid) {
                let parent_key = parent_of
                    .get(&entry.key.pid)
                    .and_then(|ppid| by_pid.get(ppid))
                    .map(|p| p.key);
                self.confirmed_members
                    .entry(entry.key)
                    .or_insert_with(|| ConfirmedMember {
                        exe_key: normalize_exe_key(&entry.exe_key),
                        original_parent_key: parent_key,
                    });
            }
        }

        // 5. Deduplica subárvores para ativar apenas 1 cliente WASAPI por raiz distinta.
        let deduped_root_pids = deduplicate_process_tree_roots(&candidate_pids, &parent_of);
        let mut root_keys: Vec<ProcessKey> = deduped_root_pids
            .into_iter()
            .filter_map(|pid| by_pid.get(&pid).map(|e| e.key))
            .collect();
        root_keys.sort();

        let excess_roots_truncated = root_keys.len().saturating_sub(self.max_roots);
        root_keys.truncate(self.max_roots);

        let covered_pids = collect_descendant_pids(
            &root_keys.iter().map(|k| k.pid).collect::<Vec<_>>(),
            &parent_of,
        );

        let prev_set: HashSet<ProcessKey> = self.active_roots.iter().copied().collect();
        let next_set: HashSet<ProcessKey> = root_keys.iter().copied().collect();

        let mut to_stop: Vec<ProcessKey> = prev_set.difference(&next_set).copied().collect();
        let mut to_start: Vec<ProcessKey> = next_set.difference(&prev_set).copied().collect();
        to_stop.sort();
        to_start.sort();

        self.active_roots = root_keys.clone();

        ReconcilePlan {
            source: self.source,
            active_roots: root_keys,
            to_start,
            to_stop,
            covered_pids,
            excess_roots_truncated,
            orphaned_siblings_retained,
        }
    }
}

/// Resultado da verificação de sobreposição de árvores de processo entre Jogo e Discord.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlapResolution {
    pub overlapping_pids: Vec<u32>,
    /// Raízes de Discord silenciadas por ambiguidade (ex.: processo dentro da árvore do jogo).
    pub silenced_discord_roots: Vec<ProcessKey>,
    /// Raízes de Jogo silenciadas se uma raiz do Jogo for descendente direta da árvore do Discord.
    pub silenced_game_roots: Vec<ProcessKey>,
}

/// Se árvores de processos entre `Jogo` e `Discord` se sobrepõem (por exemplo, um subprocesso
/// compartilhado ou overlay), identifica as raízes ambíguas que devem ser silenciadas (seção 6.3).
pub fn resolve_cross_source_overlap(
    game_plan: &ReconcilePlan,
    discord_plan: &ReconcilePlan,
    snapshot: &[ProcessSnapshotEntry],
) -> OverlapResolution {
    let mut parent_of: HashMap<u32, u32> = HashMap::with_capacity(snapshot.len());
    for entry in snapshot {
        if entry.key.pid != 0 {
            parent_of.insert(entry.key.pid, entry.parent_pid);
        }
    }

    let mut overlapping: Vec<u32> = game_plan
        .covered_pids
        .intersection(&discord_plan.covered_pids)
        .copied()
        .collect();
    overlapping.sort_unstable();

    if overlapping.is_empty() {
        return OverlapResolution::default();
    }

    let overlap_set: HashSet<u32> = overlapping.iter().copied().collect();
    let mut silenced_discord_roots = Vec::new();
    let mut silenced_game_roots = Vec::new();

    for &d_root in &discord_plan.active_roots {
        let subtree = collect_descendant_pids(&[d_root.pid], &parent_of);
        if subtree.iter().any(|p| overlap_set.contains(p)) {
            silenced_discord_roots.push(d_root);
        }
    }

    // Se uma raiz do jogo é idêntica a uma raiz do Discord (caso extremo de colisão direta),
    // silencia a raiz ambígua do Discord e preserva o jogo; se o jogo for estritamente descendente
    // do Discord sem estar na lista acima, silencia a raiz ambígua também.
    for &g_root in &game_plan.active_roots {
        let ancestors = collect_ancestor_pids(g_root.pid, &parent_of);
        if ancestors
            .iter()
            .any(|anc| discord_plan.active_roots.iter().any(|dr| dr.pid == *anc))
        {
            silenced_game_roots.push(g_root);
        }
    }

    silenced_discord_roots.sort();
    silenced_game_roots.sort();

    OverlapResolution {
        overlapping_pids: overlapping,
        silenced_discord_roots,
        silenced_game_roots,
    }
}

/// Sonda o snapshot vivo de processos do sistema operacional (ToolHelp + `GetProcessTimes` +
/// `QueryFullProcessImageNameW` no Windows; vazio fora do Windows).
pub fn snapshot_live_processes() -> Vec<ProcessSnapshotEntry> {
    #[cfg(windows)]
    {
        win_loopback::snapshot_live_processes_win()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Pool multi-cliente de captura WASAPI Process Loopback por fonte (até 4 raízes simultâneas).
#[cfg(windows)]
pub use win_loopback::{activate_process_loopback_client, ProcessLoopbackPool};

#[cfg(not(windows))]
#[derive(Debug)]
pub struct ProcessLoopbackPool {
    source: AudioSourceKind,
}

#[cfg(not(windows))]
impl ProcessLoopbackPool {
    pub fn new(source: AudioSourceKind) -> Self {
        Self { source }
    }

    pub fn source(&self) -> AudioSourceKind {
        self.source
    }

    pub fn stop_all(&mut self) {}
}

#[cfg(windows)]
mod win_loopback {
    use super::{
        decode_pcm_packet_to_stereo_f32, AudioSourceKind, CapturedAudioEvent, PcmFormat,
        ProcessKey, ProcessSnapshotEntry,
    };
    use crate::audio::resample::{PacketTimingFlags, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_HZ};
    use crate::audio::AudioError;
    use crate::detect::rules::normalize_exe_key;
    use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem::{align_of, size_of};
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use windows::core::{implement, Interface, IUnknown, GUID, HRESULT, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, FILETIME, RPC_E_CHANGED_MODE};
    use windows::Win32::Media::Audio::{
        ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
        IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
        IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY,
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
        AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject, IAgileObject_Impl, BLOB,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, SetThreadPriority,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    use windows::Win32::System::Variant::VT_BLOB;

    const WAVE_FORMAT_PCM_TAG: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID: GUID =
        GUID::from_u128(0x0000_0003_0000_0010_8000_00AA_0038_9B71);
    const HR_AUDCLNT_E_DEVICE_INVALIDATED: HRESULT = HRESULT(0x8889_0004_u32 as i32);
    const HR_AUDCLNT_E_SERVICE_NOT_RUNNING: HRESULT = HRESULT(0x8889_0010_u32 as i32);

    /// Limite de pacotes na fila do worker (~250 ms em blocos de 10 ms).
    const WORKER_EVENT_QUEUE_CAP: usize = 32;

    struct ComMtaScope {
        should_uninit: bool,
    }

    impl ComMtaScope {
        fn enter() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let should_uninit = hr.is_ok() && hr != RPC_E_CHANGED_MODE;
            Self { should_uninit }
        }
    }

    impl Drop for ComMtaScope {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    #[repr(C)]
    struct RawBlobPropVariant {
        vt: u16,
        w_reserved1: u16,
        w_reserved2: u16,
        w_reserved3: u16,
        blob: BLOB,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<RawBlobPropVariant>() == 24);
        assert!(align_of::<RawBlobPropVariant>() == 8);
    };

    #[inline]
    fn cast_propvariant_ptr<T>(raw: &RawBlobPropVariant) -> *const T {
        assert_eq!(size_of::<RawBlobPropVariant>(), size_of::<T>());
        assert_eq!(align_of::<RawBlobPropVariant>(), align_of::<T>());
        (raw as *const RawBlobPropVariant).cast::<T>()
    }

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct ActivationCompletionHandler {
        tx: Sender<Result<IAudioClient, String>>,
    }

    impl IAgileObject_Impl for ActivationCompletionHandler_Impl {}

    impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationCompletionHandler_Impl {
        fn ActivateCompleted(
            &self,
            operation: Option<&IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let outcome = match operation {
                None => Err("operação ActivateAudioInterfaceAsync ausente".to_string()),
                Some(op) => unsafe {
                    let mut activate_hr = HRESULT(-1);
                    let mut activated_unk: Option<IUnknown> = None;
                    match op.GetActivateResult(&mut activate_hr, &mut activated_unk) {
                        Err(e) => Err(format!("GetActivateResult falhou: {e}")),
                        Ok(()) => match activate_hr.ok() {
                            Err(e) => Err(format!("ActivateAudioInterfaceAsync retornou erro: {e}")),
                            Ok(()) => match activated_unk {
                                Some(unk) => unk
                                    .cast::<IAudioClient>()
                                    .map_err(|e| format!("cast IAudioClient falhou: {e}")),
                                None => Err("IAudioClient nulo após ativação".to_string()),
                            },
                        },
                    }
                },
            };
            let _ = self.tx.try_send(outcome);
            Ok(())
        }
    }

    /// Ativa um `IAudioClient` via `ActivateAudioInterfaceAsync` com
    /// `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` e `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`.
    /// Mantém parâmetros, handler e operação vivos até a conclusão assíncrona.
    pub fn activate_process_loopback_client(pid: u32) -> Result<IAudioClient, AudioError> {
        if pid == 0 {
            return Err(AudioError::InvalidConfig(
                "PID 0 inválido para Process Loopback".to_string(),
            ));
        }

        let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };

        let raw_prop = RawBlobPropVariant {
            vt: VT_BLOB.0,
            w_reserved1: 0,
            w_reserved2: 0,
            w_reserved3: 0,
            blob: BLOB {
                cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast(),
            },
        };

        let (tx, rx) = bounded::<Result<IAudioClient, String>>(1);
        let handler: IActivateAudioInterfaceCompletionHandler =
            ActivationCompletionHandler { tx }.into();

        // Mantém `operation`, `handler`, `raw_prop` e `activation_params` vivos até o `recv_timeout`.
        let _operation = unsafe {
            ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(cast_propvariant_ptr(&raw_prop)),
                &handler,
            )
            .map_err(|e| {
                AudioError::ProcessLoopbackUnavailable(format!(
                    "ActivateAudioInterfaceAsync falhou para PID {pid}: {e}"
                ))
            })?
        };

        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(client)) => Ok(client),
            Ok(Err(msg)) => Err(AudioError::ProcessLoopbackUnavailable(format!(
                "ativação Process Loopback PID {pid} falhou: {msg}"
            ))),
            Err(_) => Err(AudioError::ProcessLoopbackUnavailable(format!(
                "timeout aguardando ActivateAudioInterfaceAsync para PID {pid}"
            ))),
        }
    }

    pub(crate) fn parse_wave_format(ptr: *const WAVEFORMATEX) -> Option<PcmFormat> {
        if ptr.is_null() {
            return None;
        }
        let wf = unsafe { *ptr };
        let is_float = if wf.wFormatTag == WAVE_FORMAT_IEEE_FLOAT_TAG {
            true
        } else if wf.wFormatTag == WAVE_FORMAT_PCM_TAG {
            false
        } else if wf.wFormatTag == WAVE_FORMAT_EXTENSIBLE_TAG
            && usize::from(wf.cbSize) >= 22
        {
            let ext = unsafe { &*(ptr.cast::<WAVEFORMATEXTENSIBLE>()) };
            let sub = ext.SubFormat;
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID
        } else {
            false
        };

        Some(PcmFormat {
            channels: wf.nChannels,
            sample_rate: wf.nSamplesPerSec,
            bits_per_sample: wf.wBitsPerSample,
            block_align: wf.nBlockAlign,
            is_float,
        })
    }

    struct WorkerHandle {
        stop_flag: Arc<AtomicBool>,
        rx: Receiver<CapturedAudioEvent>,
        join: Option<JoinHandle<()>>,
    }

    impl WorkerHandle {
        fn stop_and_join(&mut self) {
            self.stop_flag.store(true, Ordering::Release);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    impl Drop for WorkerHandle {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }

    /// Pool de workers WASAPI Process Loopback por fonte (`Jogo` ou `Discord`, até 4 raízes).
    pub struct ProcessLoopbackPool {
        source: AudioSourceKind,
        workers: HashMap<ProcessKey, WorkerHandle>,
    }

    impl ProcessLoopbackPool {
        pub fn new(source: AudioSourceKind) -> Self {
            Self {
                source,
                workers: HashMap::new(),
            }
        }

        pub fn source(&self) -> AudioSourceKind {
            self.source
        }

        pub fn active_keys(&self) -> Vec<ProcessKey> {
            let mut keys: Vec<ProcessKey> = self.workers.keys().copied().collect();
            keys.sort();
            keys
        }

        /// Para workers removidos (descartando suas filas antigas) antes de iniciar os novos.
        pub fn sync_roots(&mut self, to_stop: &[ProcessKey], to_start: &[ProcessKey]) {
            for key in to_stop {
                if let Some(mut handle) = self.workers.remove(key) {
                    handle.stop_and_join();
                }
            }

            for &key in to_start {
                if self.workers.contains_key(&key) {
                    continue;
                }
                let stop_flag = Arc::new(AtomicBool::new(false));
                let worker_stop = Arc::clone(&stop_flag);
                let (tx, rx) = bounded::<CapturedAudioEvent>(WORKER_EVENT_QUEUE_CAP);
                let join = thread::Builder::new()
                    .name(format!("izanagi-loopback-{}", key.pid))
                    .spawn(move || {
                        run_process_loopback_worker(key, worker_stop, tx);
                    })
                    .ok();

                self.workers.insert(
                    key,
                    WorkerHandle {
                        stop_flag,
                        rx,
                        join,
                    },
                );
            }
        }

        /// Drena de forma não-bloqueante todos os eventos pendentes de um cliente específico.
        pub fn drain_client_events(&self, key: ProcessKey) -> Vec<CapturedAudioEvent> {
            let mut out = Vec::new();
            if let Some(worker) = self.workers.get(&key) {
                while let Ok(ev) = worker.rx.try_recv() {
                    out.push(ev);
                }
            }
            out
        }

        pub fn stop_all(&mut self) {
            for (_, mut worker) in self.workers.drain() {
                worker.stop_and_join();
            }
        }
    }

    impl Drop for ProcessLoopbackPool {
        fn drop(&mut self) {
            self.stop_all();
        }
    }

    fn run_process_loopback_worker(
        key: ProcessKey,
        stop_flag: Arc<AtomicBool>,
        tx: Sender<CapturedAudioEvent>,
    ) {
        let _com = ComMtaScope::enter();
        unsafe {
            let _ = SetThreadPriority(
                windows::Win32::System::Threading::GetCurrentThread(),
                THREAD_PRIORITY_ABOVE_NORMAL,
            );
        }

        let mut reconnect_attempts = 0u32;
        while !stop_flag.load(Ordering::Acquire) {
            if !is_process_key_alive(key) {
                let _ = tx.try_send(CapturedAudioEvent::StreamLost {
                    reason: format!("processo PID {} encerrou", key.pid),
                });
                break;
            }

            match run_single_loopback_session(key.pid, &stop_flag, &tx) {
                Ok(()) => break,
                Err(err) => {
                    let _ = tx.try_send(CapturedAudioEvent::StreamLost {
                        reason: err.to_string(),
                    });
                    if stop_flag.load(Ordering::Acquire) || !is_process_key_alive(key) {
                        break;
                    }
                    reconnect_attempts = reconnect_attempts.saturating_add(1);
                    let backoff_ms = (100u64 * u64::from(reconnect_attempts.min(5))).min(500);
                    thread::sleep(Duration::from_millis(backoff_ms));
                }
            }
        }
    }

    fn run_single_loopback_session(
        pid: u32,
        stop_flag: &AtomicBool,
        tx: &Sender<CapturedAudioEvent>,
    ) -> Result<(), AudioError> {
        let audio_client = activate_process_loopback_client(pid)?;

        let desired_fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
            nChannels: AUDIO_CHANNELS as u16,
            nSamplesPerSec: AUDIO_SAMPLE_RATE_HZ,
            nAvgBytesPerSec: AUDIO_SAMPLE_RATE_HZ * (AUDIO_CHANNELS as u32) * 4,
            nBlockAlign: (AUDIO_CHANNELS as u16) * 4,
            wBitsPerSample: 32,
            cbSize: 0,
        };

        let mut pcm_fmt = PcmFormat::stereo_f32_48k();
        let init_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

        let init_res = unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                init_flags,
                200_000, // 20 ms
                0,
                &desired_fmt,
                None,
            )
        };

        if let Err(first_err) = init_res {
            // Tenta novamente com o MixFormat nativo se o endpoint recusar autoconvert.
            let mix_ptr = unsafe { audio_client.GetMixFormat() }.map_err(|_| {
                AudioError::WasapiError(format!(
                    "IAudioClient::Initialize Process Loopback falhou para PID {pid}: {first_err}"
                ))
            })?;
            let parsed = parse_wave_format(mix_ptr);
            let retry_res = unsafe {
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    200_000,
                    0,
                    mix_ptr,
                    None,
                )
            };
            unsafe {
                CoTaskMemFree(Some(mix_ptr.cast::<c_void>()));
            }
            retry_res.map_err(|e| {
                AudioError::WasapiError(format!(
                    "IAudioClient::Initialize (mix format) falhou para PID {pid}: {e}"
                ))
            })?;
            if let Some(f) = parsed {
                pcm_fmt = f;
            }
        }

        let capture_client: IAudioCaptureClient = unsafe {
            audio_client.GetService().map_err(|e| {
                AudioError::WasapiError(format!("GetService<IAudioCaptureClient> falhou: {e}"))
            })?
        };

        unsafe {
            audio_client.Start().map_err(|e| {
                AudioError::WasapiError(format!("IAudioClient::Start falhou para PID {pid}: {e}"))
            })?;
        }

        let mut idle_polls = 0u32;
        let mut scratch_stereo: Vec<[f32; AUDIO_CHANNELS]> = Vec::with_capacity(1024);

        while !stop_flag.load(Ordering::Acquire) {
            let mut got_any_packet = false;
            loop {
                let packet_frames = match unsafe { capture_client.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(e)
                        if e.code() == HR_AUDCLNT_E_DEVICE_INVALIDATED
                            || e.code() == HR_AUDCLNT_E_SERVICE_NOT_RUNNING =>
                    {
                        unsafe {
                            let _ = audio_client.Stop();
                        }
                        return Err(AudioError::DeviceInvalidated(format!(
                            "Process Loopback PID {pid} invalidado: {e}"
                        )));
                    }
                    Err(e) => {
                        unsafe {
                            let _ = audio_client.Stop();
                        }
                        return Err(AudioError::WasapiError(format!(
                            "GetNextPacketSize PID {pid} falhou: {e}"
                        )));
                    }
                };

                if packet_frames == 0 {
                    break;
                }

                got_any_packet = true;
                idle_polls = 0;

                let mut data_ptr: *mut u8 = null_mut();
                let mut num_frames: u32 = 0;
                let mut raw_flags: u32 = 0;
                let mut dev_pos: u64 = 0;
                let mut qpc_pos: u64 = 0;

                let get_res = unsafe {
                    capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut num_frames,
                        &mut raw_flags,
                        Some(&mut dev_pos),
                        Some(&mut qpc_pos),
                    )
                };

                if let Err(e) = get_res {
                    unsafe {
                        let _ = audio_client.Stop();
                    }
                    return Err(AudioError::WasapiError(format!(
                        "GetBuffer PID {pid} falhou: {e}"
                    )));
                }

                let flags = PacketTimingFlags {
                    silent: (raw_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                        || data_ptr.is_null(),
                    data_discontinuity: (raw_flags
                        & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32))
                        != 0,
                    timestamp_error: (raw_flags & (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32))
                        != 0,
                };

                if num_frames > 0 {
                    if flags.silent {
                        scratch_stereo.clear();
                        scratch_stereo.resize(num_frames as usize, [0.0, 0.0]);
                    } else {
                        let byte_len =
                            (num_frames as usize).saturating_mul(usize::from(pcm_fmt.block_align));
                        let raw_slice = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                        decode_pcm_packet_to_stereo_f32(
                            raw_slice,
                            num_frames as usize,
                            &pcm_fmt,
                            &mut scratch_stereo,
                        );
                    }

                    // A posição QPC retornada por GetBuffer já está em unidades de 100 ns (seção 6.1).
                    let qpc_100ns = if qpc_pos > 0 && !flags.timestamp_error {
                        i64::try_from(qpc_pos).ok()
                    } else {
                        None
                    };

                    let ev = CapturedAudioEvent::Packet {
                        frames_stereo: scratch_stereo.clone(),
                        sample_rate: pcm_fmt.sample_rate,
                        device_position: dev_pos,
                        qpc_100ns,
                        flags,
                    };
                    if let Err(TrySendError::Disconnected(_)) = tx.try_send(ev) {
                        let _ = unsafe { capture_client.ReleaseBuffer(num_frames) };
                        unsafe {
                            let _ = audio_client.Stop();
                        }
                        return Ok(());
                    }
                }

                // Sempre liberar o buffer WASAPI mesmo em erro de envio.
                let _ = unsafe { capture_client.ReleaseBuffer(num_frames) };
            }

            if !got_any_packet {
                idle_polls = idle_polls.saturating_add(1);
                // Após ~40 ms sem pacotes (`GetNextPacketSize == 0`), sinaliza ociosidade ao resampler
                // para congelar/resetar o integrador PI (evitando saturação em +300 ppm).
                if idle_polls == 8 || (idle_polls > 8 && idle_polls % 20 == 0) {
                    let _ = tx.try_send(CapturedAudioEvent::Idle);
                }
            }

            thread::sleep(Duration::from_millis(5));
        }

        unsafe {
            let _ = audio_client.Stop();
        }
        Ok(())
    }

    fn query_process_identity_win(pid: u32) -> Option<(u64, String)> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut creation = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            let times_ok =
                GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).is_ok();

            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let name_ok = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(handle);

            if !times_ok {
                return None;
            }
            let creation_100ns =
                (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
            let exe = if name_ok && len > 0 {
                normalize_exe_key(&String::from_utf16_lossy(&buf[..len as usize]))
            } else {
                String::new()
            };
            Some((creation_100ns, exe))
        }
    }

    fn is_process_key_alive(key: ProcessKey) -> bool {
        match query_process_identity_win(key.pid) {
            Some((creation, _)) => creation == key.creation_time_100ns,
            None => false,
        }
    }

    pub(super) fn snapshot_live_processes_win() -> Vec<ProcessSnapshotEntry> {
        let mut entries = Vec::new();
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return entries;
            };
            let mut pe = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snap, &mut pe).is_ok() {
                loop {
                    let pid = pe.th32ProcessID;
                    if pid != 0 {
                        let nul = pe
                            .szExeFile
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(pe.szExeFile.len());
                        let fallback_exe =
                            normalize_exe_key(&String::from_utf16_lossy(&pe.szExeFile[..nul]));
                        if let Some((creation_time_100ns, full_exe)) =
                            query_process_identity_win(pid)
                        {
                            let exe_key = if full_exe.is_empty() {
                                fallback_exe
                            } else {
                                full_exe
                            };
                            entries.push(ProcessSnapshotEntry {
                                key: ProcessKey {
                                    pid,
                                    creation_time_100ns,
                                },
                                parent_pid: pe.th32ParentProcessID,
                                exe_key,
                            });
                        }
                    }
                    if Process32NextW(snap, &mut pe).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
        entries
    }
}
