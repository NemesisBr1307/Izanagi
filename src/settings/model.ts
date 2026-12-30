import type {
  AppConfigDto,
  AutostartStatusDto,
  CatalogGameRuleDto,
  ConfigPatchDto,
  ConfigStateDto,
  GameRecordDto,
  ShortcutActionName,
  ShortcutBindingDto,
  ShortcutModifiersDto,
} from "../bridge/types";

export const GB_DECIMAL = 1_000_000_000;
export const DEFAULT_AAC_STREAM_COUNT = 4;
export const DEFAULT_THUMBNAIL_INTERVAL_SECS = 2;
export const DEFAULT_ESTIMATED_JPEG_BYTES = 8_000;

export interface StorageBudgetEstimate {
  bytesPerSecond: number;
  estimatedRetentionBytes: number;
  estimatedRetentionGb: number;
  effectiveBudgetBytes: number;
  effectiveDurationSecs: number;
  limitedByVolumeFree: boolean;
}

export interface BufferRootConflictError {
  message: string;
  jobIds: string[];
}

export interface SettingsDraftState {
  loaded: boolean;
  serverConfig: AppConfigDto | null;
  draft: AppConfigDto | null;
  shortcuts: ShortcutBindingDto[];
  draftShortcuts: ShortcutBindingDto[];
  games: GameRecordDto[];
  managedBytes: number;
  freeVolumeBytes: number;
  autostart: AutostartStatusDto | null;
  dirty: boolean;
  shortcutsDirty: boolean;
  externalRevisionNotice: string | null;
  revisionConflict: string | null;
  activeJobBufferError: BufferRootConflictError | null;
  saveError: string | null;
  shortcutError: string | null;
}

export type SettingsDraftAction =
  | { type: "LOADED"; payload: ConfigStateDto }
  | { type: "EXTERNAL_CONFIG_CHANGED"; revision: string | null }
  | { type: "PATCH_DRAFT"; updater: (current: AppConfigDto) => AppConfigDto }
  | { type: "DISCARD_DRAFT" }
  | { type: "SAVED_SUCCESS"; config: AppConfigDto }
  | { type: "SAVE_FAILED"; error: string }
  | { type: "UPDATE_SHORTCUT_DRAFT"; bindings: ShortcutBindingDto[] }
  | { type: "DISCARD_SHORTCUTS" }
  | { type: "SHORTCUTS_SAVED"; bindings: ShortcutBindingDto[] }
  | { type: "SHORTCUTS_FAILED"; error: string }
  | { type: "AUTOSTART_UPDATED"; status: AutostartStatusDto };

export function cloneConfig(cfg: AppConfigDto): AppConfigDto {
  return {
    ...cfg,
    audio: { ...cfg.audio },
    allowlist: [...cfg.allowlist],
    blocklist: [...cfg.blocklist],
    known_catalog: cfg.known_catalog.map((item) => ({ ...item })),
  };
}

export function cloneShortcuts(bindings: ShortcutBindingDto[]): ShortcutBindingDto[] {
  return bindings.map((b) => ({
    ...b,
    modifiers: { ...b.modifiers },
  }));
}

export function createInitialSettingsDraftState(): SettingsDraftState {
  return {
    loaded: false,
    serverConfig: null,
    draft: null,
    shortcuts: [],
    draftShortcuts: [],
    games: [],
    managedBytes: 0,
    freeVolumeBytes: 0,
    autostart: null,
    dirty: false,
    shortcutsDirty: false,
    externalRevisionNotice: null,
    revisionConflict: null,
    activeJobBufferError: null,
    saveError: null,
    shortcutError: null,
  };
}

/**
 * Compara o rascunho com a configuração autoritativa do servidor.
 */
export function isConfigDraftDirty(
  base: AppConfigDto | null,
  draft: AppConfigDto | null
): boolean {
  if (!base || !draft) return false;
  return Object.keys(buildConfigPatch(base, draft)).length > 0;
}

export function areShortcutsDirty(
  base: ShortcutBindingDto[],
  draft: ShortcutBindingDto[]
): boolean {
  if (base.length !== draft.length) return true;
  for (let i = 0; i < base.length; i += 1) {
    const a = base[i];
    const b = draft[i];
    if (
      a.id !== b.id ||
      a.action !== b.action ||
      a.vk !== b.vk ||
      a.modifiers.ctrl !== b.modifiers.ctrl ||
      a.modifiers.alt !== b.modifiers.alt ||
      a.modifiers.shift !== b.modifiers.shift ||
      a.modifiers.win !== b.modifiers.win
    ) {
      return true;
    }
  }
  return false;
}

/**
 * Espelha exatamente `AppConfig::affects_active_media_pipeline` do núcleo (Spec §6.5).
 * Alterar apenas regras de detecção, export_root, retenção ou política de pausa NÃO exige
 * recriação do pipeline de mídia.
 */
export function affectsActiveMediaPipeline(
  base: AppConfigDto | null,
  draft: AppConfigDto | null
): boolean {
  if (!base || !draft) return false;
  return (
    base.buffer_root.trim() !== draft.buffer_root.trim() ||
    base.max_width !== draft.max_width ||
    base.max_height !== draft.max_height ||
    base.fps !== draft.fps ||
    base.video_bitrate_bps !== draft.video_bitrate_bps ||
    base.aac_bitrate_bps !== draft.aac_bitrate_bps ||
    base.ultrawide_16_9_crop !== draft.ultrawide_16_9_crop ||
    base.allow_software_h264 !== draft.allow_software_h264 ||
    base.audio.microphone_enabled !== draft.audio.microphone_enabled
  );
}

function stringArraysEqual(a: string[], b: string[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

function catalogArraysEqual(a: CatalogGameRuleDto[], b: CatalogGameRuleDto[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    if (a[i].exe_key !== b[i].exe_key || a[i].display_name !== b[i].display_name) {
      return false;
    }
  }
  return true;
}

function audioConfigsEqual(a: AppConfigDto["audio"], b: AppConfigDto["audio"]): boolean {
  return (
    Math.abs(a.game_gain - b.game_gain) < 0.0005 &&
    Math.abs(a.discord_gain - b.discord_gain) < 0.0005 &&
    Math.abs(a.mic_gain - b.mic_gain) < 0.0005 &&
    a.game_muted === b.game_muted &&
    a.discord_muted === b.discord_muted &&
    a.mic_muted === b.mic_muted &&
    a.microphone_enabled === b.microphone_enabled
  );
}

/**
 * Monta um `ConfigPatch` mínimo contendo apenas os campos realmente modificados pelo usuário.
 * Omite campos de pausa quando não alterados e preserva campos extras aninhados de `audio`
 * para não destruir metadados desconhecidos em builds offline (Spec §6.5).
 */
export function buildConfigPatch(base: AppConfigDto, draft: AppConfigDto): ConfigPatchDto {
  const patch: ConfigPatchDto = {};

  if (draft.buffer_root.trim() !== base.buffer_root.trim()) {
    patch.buffer_root = draft.buffer_root.trim();
  }
  if (draft.export_root.trim() !== base.export_root.trim()) {
    patch.export_root = draft.export_root.trim();
  }
  if (draft.max_width !== base.max_width) patch.max_width = draft.max_width;
  if (draft.max_height !== base.max_height) patch.max_height = draft.max_height;
  if (draft.fps !== base.fps) patch.fps = draft.fps;
  if (draft.video_bitrate_bps !== base.video_bitrate_bps) {
    patch.video_bitrate_bps = draft.video_bitrate_bps;
  }
  if (draft.aac_bitrate_bps !== base.aac_bitrate_bps) {
    patch.aac_bitrate_bps = draft.aac_bitrate_bps;
  }
  if (draft.retention_secs !== base.retention_secs) {
    patch.retention_secs = draft.retention_secs;
  }
  if (draft.max_buffer_bytes !== base.max_buffer_bytes) {
    patch.max_buffer_bytes = draft.max_buffer_bytes;
  }
  if (draft.min_free_reserve_bytes !== base.min_free_reserve_bytes) {
    patch.min_free_reserve_bytes = draft.min_free_reserve_bytes;
  }
  if (draft.pause_resource_release_ms !== base.pause_resource_release_ms) {
    patch.pause_resource_release_ms = draft.pause_resource_release_ms;
  }
  if (draft.stability_ms !== base.stability_ms) {
    patch.stability_ms = draft.stability_ms;
  }
  if (draft.strict_mode !== base.strict_mode) {
    patch.strict_mode = draft.strict_mode;
  }
  if (draft.auto_record_on_start !== base.auto_record_on_start) {
    patch.auto_record_on_start = draft.auto_record_on_start;
  }
  if (draft.pause_when_minimized !== base.pause_when_minimized) {
    patch.pause_when_minimized = draft.pause_when_minimized;
  }
  if (draft.pause_on_focus_loss !== base.pause_on_focus_loss) {
    patch.pause_on_focus_loss = draft.pause_on_focus_loss;
  }
  if (draft.allow_software_h264 !== base.allow_software_h264) {
    patch.allow_software_h264 = draft.allow_software_h264;
  }
  if (draft.ultrawide_16_9_crop !== base.ultrawide_16_9_crop) {
    patch.ultrawide_16_9_crop = draft.ultrawide_16_9_crop;
  }
  if (!audioConfigsEqual(base.audio, draft.audio)) {
    // Mantém quaisquer campos extras preservados no objeto `audio` original.
    patch.audio = {
      ...base.audio,
      ...draft.audio,
    };
  }
  if (!stringArraysEqual(base.allowlist, draft.allowlist)) {
    patch.allowlist = [...draft.allowlist];
  }
  if (!stringArraysEqual(base.blocklist, draft.blocklist)) {
    patch.blocklist = [...draft.blocklist];
  }
  if (!catalogArraysEqual(base.known_catalog, draft.known_catalog)) {
    patch.known_catalog = draft.known_catalog.map((c) => ({ ...c }));
  }

  return patch;
}

/**
 * Classifica um erro de `set_config` entre conflito de revisão otimista, recusa de troca
 * de `buffer_root` por planos/jobs ativos ou erro de validação genérico.
 */
export function parseBufferRootConflictError(rawMessage: string): BufferRootConflictError | null {
  const lower = rawMessage.toLowerCase();
  const isBufferBusy =
    (lower.includes("buffer_root") || lower.includes("troca de buffer")) &&
    (lower.includes("ativo") ||
      lower.includes("plan") ||
      lower.includes("export") ||
      lower.includes("job") ||
      lower.includes("andamento"));
  if (!isBufferBusy) return null;

  const ids = new Set<string>();
  const matches = rawMessage.matchAll(/(?:job|export|plan|id)[s#:\s=]*([a-z0-9_-]+)/gi);
  for (const m of matches) {
    const candidate = m[1];
    if (candidate && /\d/.test(candidate)) {
      ids.add(candidate);
    }
  }
  const bracketList = rawMessage.match(/\[([^\]]+)\]/g) ?? [];
  for (const chunk of bracketList) {
    for (const part of chunk.slice(1, -1).split(",")) {
      const cleaned = part.trim().replace(/^["']|["']$/g, "");
      if (cleaned && /\d/.test(cleaned)) {
        ids.add(cleaned);
      }
    }
  }

  return {
    message: rawMessage,
    jobIds: Array.from(ids),
  };
}

export function isRevisionConflictError(rawMessage: string): boolean {
  const lower = rawMessage.toLowerCase();
  return (
    lower.includes("conflito de revisão") ||
    lower.includes("revisionconflict") ||
    lower.includes("revision conflict") ||
    lower.includes("expected_revision")
  );
}

/**
 * Máquina de estados do formulário de Configurações.
 * Garante que um evento `config-changed` externo NUNCA descarte silenciosamente um rascunho
 * sujo do usuário (Spec §6.5).
 */
export function settingsDraftReducer(
  state: SettingsDraftState,
  action: SettingsDraftAction
): SettingsDraftState {
  switch (action.type) {
    case "LOADED": {
      const serverConfig = cloneConfig(action.payload.config);
      const shortcuts = cloneShortcuts(action.payload.shortcuts);
      const managedBytes = Number(action.payload.managedBytes) || 0;
      const freeVolumeBytes = Number(action.payload.freeVolumeBytes) || 0;

      // Se o usuário já tem alterações não salvas, atualizamos apenas os metadados de servidor
      // e exibimos aviso sem perder o rascunho local.
      if (state.loaded && state.dirty && state.draft) {
        return {
          ...state,
          serverConfig,
          games: action.payload.games,
          managedBytes,
          freeVolumeBytes,
          autostart: action.payload.autostart,
          shortcuts: state.shortcutsDirty ? state.shortcuts : shortcuts,
          draftShortcuts: state.shortcutsDirty ? state.draftShortcuts : cloneShortcuts(shortcuts),
          externalRevisionNotice:
            state.serverConfig && state.serverConfig.revision !== serverConfig.revision
              ? `A configuração foi alterada externamente (revisão ${serverConfig.revision}). Suas edições locais foram preservadas — recarregue ou revise antes de salvar.`
              : state.externalRevisionNotice,
        };
      }

      return {
        ...state,
        loaded: true,
        serverConfig,
        draft: cloneConfig(serverConfig),
        shortcuts,
        draftShortcuts: cloneShortcuts(shortcuts),
        games: action.payload.games,
        managedBytes,
        freeVolumeBytes,
        autostart: action.payload.autostart,
        dirty: false,
        shortcutsDirty: false,
        externalRevisionNotice: null,
        revisionConflict: null,
        activeJobBufferError: null,
        saveError: null,
        shortcutError: null,
      };
    }

    case "EXTERNAL_CONFIG_CHANGED": {
      if (!state.loaded) return state;
      if (state.dirty) {
        const revLabel = action.revision ? ` (revisão ${action.revision})` : "";
        return {
          ...state,
          externalRevisionNotice: `Configuração atualizada externamente${revLabel}. Suas edições em rascunho foram preservadas; clique em "Recarregar do núcleo" para descartá-las ou tente salvar novamente.`,
        };
      }
      return state;
    }

    case "PATCH_DRAFT": {
      if (!state.draft || !state.serverConfig) return state;
      const nextDraft = action.updater(cloneConfig(state.draft));
      return {
        ...state,
        draft: nextDraft,
        dirty: isConfigDraftDirty(state.serverConfig, nextDraft),
        saveError: null,
        revisionConflict: null,
        activeJobBufferError: null,
      };
    }

    case "DISCARD_DRAFT": {
      if (!state.serverConfig) return state;
      return {
        ...state,
        draft: cloneConfig(state.serverConfig),
        dirty: false,
        externalRevisionNotice: null,
        revisionConflict: null,
        activeJobBufferError: null,
        saveError: null,
      };
    }

    case "SAVED_SUCCESS": {
      const updated = cloneConfig(action.config);
      return {
        ...state,
        serverConfig: updated,
        draft: cloneConfig(updated),
        dirty: false,
        externalRevisionNotice: null,
        revisionConflict: null,
        activeJobBufferError: null,
        saveError: null,
      };
    }

    case "SAVE_FAILED": {
      const isConflict = isRevisionConflictError(action.error);
      const bufferConflict = parseBufferRootConflictError(action.error);
      return {
        ...state,
        revisionConflict: isConflict ? action.error : null,
        activeJobBufferError: bufferConflict,
        saveError: isConflict || bufferConflict ? null : action.error,
      };
    }

    case "UPDATE_SHORTCUT_DRAFT": {
      const nextBindings = cloneShortcuts(action.bindings);
      return {
        ...state,
        draftShortcuts: nextBindings,
        shortcutsDirty: areShortcutsDirty(state.shortcuts, nextBindings),
        shortcutError: null,
      };
    }

    case "DISCARD_SHORTCUTS": {
      return {
        ...state,
        draftShortcuts: cloneShortcuts(state.shortcuts),
        shortcutsDirty: false,
        shortcutError: null,
      };
    }

    case "SHORTCUTS_SAVED": {
      const saved = cloneShortcuts(action.bindings);
      return {
        ...state,
        shortcuts: saved,
        draftShortcuts: cloneShortcuts(saved),
        shortcutsDirty: false,
        shortcutError: null,
      };
    }

    case "SHORTCUTS_FAILED": {
      return {
        ...state,
        shortcutError: action.error,
      };
    }

    case "AUTOSTART_UPDATED": {
      return {
        ...state,
        autostart: action.status,
      };
    }
  }
}

/**
 * Espelha a fórmula de orçamento de armazenamento de `izanagi-core/src/engine/config.rs`.
 */
export function estimateStorageBudget(
  draft: AppConfigDto,
  managedBytes: number,
  freeVolumeBytes: number
): StorageBudgetEstimate {
  const totalBps = draft.video_bitrate_bps + DEFAULT_AAC_STREAM_COUNT * draft.aac_bitrate_bps;
  const mediaBytesPerSec = Math.floor((totalBps * 102) / 800);
  const thumbBytesPerSec = Math.floor(
    DEFAULT_ESTIMATED_JPEG_BYTES / DEFAULT_THUMBNAIL_INTERVAL_SECS
  );
  const bytesPerSecond = Math.max(1, mediaBytesPerSec + thumbBytesPerSec);

  const estimatedRetentionBytes = bytesPerSecond * draft.retention_secs;
  const estimatedRetentionGb = estimatedRetentionBytes / GB_DECIMAL;

  const availableForBuffer = Math.max(
    0,
    managedBytes + Math.max(0, freeVolumeBytes - draft.min_free_reserve_bytes)
  );
  const effectiveBudgetBytes = Math.min(draft.max_buffer_bytes, availableForBuffer);
  const effectiveDurationSecs = Math.floor(effectiveBudgetBytes / bytesPerSecond);

  return {
    bytesPerSecond,
    estimatedRetentionBytes,
    estimatedRetentionGb,
    effectiveBudgetBytes,
    effectiveDurationSecs,
    limitedByVolumeFree: availableForBuffer < draft.max_buffer_bytes,
  };
}

export function normalizeRuleEntry(raw: string): string {
  const trimmed = raw.trim().replace(/^["']|["']$/g, "");
  if (!trimmed) return "";
  if (trimmed.toLowerCase().startsWith("uwp:")) {
    return trimmed.toLowerCase();
  }
  return trimmed.replace(/\//g, "\\").toLowerCase();
}

export function appendUniqueRules(existing: string[], additions: string[]): string[] {
  const seen = new Set(existing.map(normalizeRuleEntry).filter(Boolean));
  const next = [...existing];
  for (const raw of additions) {
    const norm = normalizeRuleEntry(raw);
    if (!norm || seen.has(norm)) continue;
    seen.add(norm);
    next.push(norm);
  }
  return next;
}

export function removeRule(existing: string[], target: string): string[] {
  const normTarget = normalizeRuleEntry(target);
  return existing.filter((entry) => normalizeRuleEntry(entry) !== normTarget);
}

/**
 * Formata uma duração em segundos para exibição legível (ex.: "2h 00min", "45 min").
 */
export function formatDurationShortPtBr(totalSecs: number): string {
  if (!Number.isFinite(totalSecs) || totalSecs <= 0) return "0 min";
  const rounded = Math.round(totalSecs);
  const hours = Math.floor(rounded / 3600);
  const mins = Math.floor((rounded % 3600) / 60);
  if (hours > 0) {
    return `${hours}h ${String(mins).padStart(2, "0")}min`;
  }
  if (mins > 0) {
    return `${mins} min`;
  }
  return `${rounded} s`;
}

export function translateShortcutActionPtBr(action: ShortcutActionName): string {
  switch (action) {
    case "save_last":
      return "Salvar últimos 30 s";
    case "toggle_recording":
      return "Pausar / Retomar captura";
    case "open_ui":
      return "Abrir janela do Izanagi";
  }
}

export function vkToKeyName(vk: number): string {
  if (vk >= 0x70 && vk <= 0x7b) {
    return `F${vk - 0x6f}`;
  }
  if (vk >= 0x41 && vk <= 0x5a) {
    return String.fromCharCode(vk);
  }
  if (vk >= 0x30 && vk <= 0x39) {
    return String.fromCharCode(vk);
  }
  return `VK_${vk}`;
}

export function formatShortcutLabel(modifiers: ShortcutModifiersDto, vk: number): string {
  const parts: string[] = [];
  if (modifiers.ctrl) parts.push("Ctrl");
  if (modifiers.alt) parts.push("Alt");
  if (modifiers.shift) parts.push("Shift");
  if (modifiers.win) parts.push("Win");
  parts.push(vkToKeyName(vk));
  return parts.join("+");
}

export function keyboardCodeToVk(code: string): number | null {
  const fMatch = /^F(\d{1,2})$/.exec(code);
  if (fMatch) {
    const n = Number(fMatch[1]);
    if (n >= 1 && n <= 12) return 0x6f + n;
  }
  const keyMatch = /^Key([A-Z])$/.exec(code);
  if (keyMatch) {
    return keyMatch[1].charCodeAt(0);
  }
  const digitMatch = /^Digit([0-9])$/.exec(code);
  if (digitMatch) {
    return digitMatch[1].charCodeAt(0);
  }
  return null;
}

export function captureShortcutFromKeyboardEvent(
  event: Pick<KeyboardEvent, "code" | "ctrlKey" | "altKey" | "shiftKey" | "metaKey">,
  current: ShortcutBindingDto
): { binding?: ShortcutBindingDto; error?: string } {
  const vk = keyboardCodeToVk(event.code);
  if (vk === null) {
    return { error: "Use uma tecla F1–F12, A–Z ou 0–9 combinada com modificadores." };
  }
  const modifiers: ShortcutModifiersDto = {
    ctrl: event.ctrlKey,
    alt: event.altKey,
    shift: event.shiftKey,
    win: event.metaKey,
  };
  if (!modifiers.ctrl && !modifiers.alt && !modifiers.shift && !modifiers.win) {
    return { error: "Atalhos globais exigem ao menos um modificador (Ctrl, Alt, Shift ou Win)." };
  }
  return {
    binding: {
      ...current,
      modifiers,
      vk,
      label: formatShortcutLabel(modifiers, vk),
    },
  };
}

export function defaultShortcutBindings(): ShortcutBindingDto[] {
  return [
    {
      id: 1,
      action: "save_last",
      modifiers: { ctrl: true, alt: true, shift: false, win: false },
      vk: 0x78,
      label: "Ctrl+Alt+F9",
    },
    {
      id: 2,
      action: "toggle_recording",
      modifiers: { ctrl: true, alt: true, shift: false, win: false },
      vk: 0x79,
      label: "Ctrl+Alt+F10",
    },
    {
      id: 3,
      action: "open_ui",
      modifiers: { ctrl: true, alt: true, shift: false, win: false },
      vk: 0x7a,
      label: "Ctrl+Alt+F11",
    },
  ];
}

export const RESOLUTION_PRESETS: ReadonlyArray<{
  label: string;
  width: number;
  height: number;
}> = [
  { label: "1280×720 (HD 720p)", width: 1280, height: 720 },
  { label: "1600×900 (HD+)", width: 1600, height: 900 },
  { label: "1920×1080 (Full HD 1080p)", width: 1920, height: 1080 },
  { label: "2560×1440 (QHD 1440p)", width: 2560, height: 1440 },
];

export const FPS_PRESETS = [30, 60] as const;

export const AAC_BITRATE_PRESETS = [96_000, 128_000, 160_000, 192_000, 256_000] as const;
