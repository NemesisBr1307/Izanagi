import { describe, expect, it } from "vitest";
import type { ExportItemDto } from "../../bridge/types";
import {
  ALL_EXPORT_STATES,
  extractFileName,
  filterExportsList,
  getExportStateMeta,
  resolveExportDisplayFiles,
  translateExportErrorPtBr,
  translateExportModePtBr,
  translateExportStrategyPtBr,
  translateUploadStatePtBr,
} from "../model";

function makeExport(overrides: Partial<ExportItemDto> = {}): ExportItemDto {
  return {
    exportId: "101",
    requestKey: "req-101",
    sessionId: "10",
    gameName: "Elden Ring",
    inMs: "0",
    outMs: "30000",
    actualInMs: "0",
    actualOutMs: "30000",
    mode: "mixed",
    strategy: "compact",
    state: "local_ready",
    localPath: "C:\\Users\\Demo\\Videos\\IzanagiClips\\EldenRing_101.mp4",
    outputPaths: ["C:\\Users\\Demo\\Videos\\IzanagiClips\\EldenRing_101.mp4"],
    outputFiles: [
      {
        path: "C:\\Users\\Demo\\Videos\\IzanagiClips\\EldenRing_101.mp4",
        exists: true,
      },
    ],
    localSizeBytes: "24500000",
    errorCode: null,
    uploadState: "off",
    createdUtcMs: "1760000000000",
    updatedUtcMs: "1760000005000",
    ...overrides,
  };
}

describe("Lote 4 — Exportações (modelo, 7 estados, multi-parte, upload_state e erro)", () => {
  it("traduz todos os 7 estados de exportação em PT-BR com progresso e cancelabilidade corretos", () => {
    expect(ALL_EXPORT_STATES).toHaveLength(7);

    const cases: Array<[string, string, boolean, boolean]> = [
      ["planning", "Planejando", true, false],
      ["awaiting_tail", "Aguardando a gravação", true, false],
      ["queued", "Na fila", true, false],
      ["remuxing", "Salvando vídeo", true, false],
      ["local_ready", "Pronto", false, true],
      ["failed", "Falhou", false, true],
      ["cancelled", "Cancelado", false, true],
    ];

    for (const [state, label, cancellable, terminal] of cases) {
      const meta = getExportStateMeta(state);
      expect(meta.label).toBe(label);
      expect(meta.isCancellable).toBe(cancellable);
      expect(meta.isTerminal).toBe(terminal);
    }
  });

  it("exibe arquivo único e múltiplas partes (_part01/_part02) sem inventar caminhos ausentes", () => {
    const single = makeExport();
    const singleFiles = resolveExportDisplayFiles(single);
    expect(singleFiles).toHaveLength(1);
    expect(singleFiles[0].exists).toBe(true);
    expect(extractFileName(singleFiles[0].path)).toBe("EldenRing_101.mp4");

    const multi = makeExport({
      strategy: "split_by_run_no",
      outputPaths: [
        "C:\\Clips\\Boss_part01.mp4",
        "C:\\Clips\\Boss_part02.mp4",
      ],
      outputFiles: [
        { path: "C:\\Clips\\Boss_part01.mp4", exists: true },
        { path: "C:\\Clips\\Boss_part02.mp4", exists: false },
      ],
    });
    const multiFiles = resolveExportDisplayFiles(multi);
    expect(multiFiles).toHaveLength(2);
    expect(multiFiles[0]).toEqual({
      path: "C:\\Clips\\Boss_part01.mp4",
      exists: true,
    });
    expect(multiFiles[1]).toEqual({
      path: "C:\\Clips\\Boss_part02.mp4",
      exists: false,
    });

    // Quando outputPaths está vazio e outputFiles ausente, NÃO inventa caminho de `localPath`.
    const withoutPaths = makeExport({
      outputPaths: [],
      outputFiles: undefined,
    });
    expect(resolveExportDisplayFiles(withoutPaths)).toEqual([]);
  });

  it("mantém upload_state separado do estado local sem oferecer ação de upload", () => {
    const offState = translateUploadStatePtBr("off");
    expect(offState.label).toContain("somente local");
    expect(offState.showRemoteDetail).toBe(false);

    expect(translateUploadStatePtBr(undefined).showRemoteDetail).toBe(false);

    const pendingState = translateUploadStatePtBr("pending");
    expect(pendingState.label).toContain("pendente");
    expect(pendingState.showRemoteDetail).toBe(true);

    const sharedState = translateUploadStatePtBr("shared");
    expect(sharedState.label).toContain("compartilhado");
    expect(sharedState.showRemoteDetail).toBe(true);
  });

  it("traduz modos, estratégias, códigos de erro e extrai nomes de arquivos Windows/POSIX", () => {
    expect(translateExportModePtBr("mixed")).toContain("Som combinado");
    expect(translateExportModePtBr("editing")).toContain("Para edição");
    expect(translateExportStrategyPtBr("compact", 1)).toContain("Arquivo único");
    expect(translateExportStrategyPtBr("split_by_run_no", 2)).toContain("Dividido em 2 partes");
    expect(translateExportErrorPtBr("persist_output_paths_failed")).toContain("registrar");
    expect(translateExportErrorPtBr("remux_failed")).toContain("MP4");
    expect(translateExportErrorPtBr("tail_incomplete")).toContain("30 segundos");
    expect(translateExportErrorPtBr(null)).toBeNull();
    expect(extractFileName("D:\\Clips\\Match_part02.mp4")).toBe("Match_part02.mp4");
  });

  it("filtra exportações por categoria (all/active/ready/issues) e busca textual", () => {
    const list = [
      makeExport({ exportId: "1", gameName: "Hades II", state: "remuxing" }),
      makeExport({ exportId: "2", gameName: "Balatro", state: "local_ready" }),
      makeExport({
        exportId: "3",
        gameName: "Cyberpunk 2077",
        state: "failed",
        errorCode: "remux_failed",
      }),
      makeExport({ exportId: "4", gameName: "Hades II", state: "cancelled" }),
    ];

    expect(filterExportsList(list, "all", "")).toHaveLength(4);
    expect(filterExportsList(list, "active", "")).toHaveLength(1);
    expect(filterExportsList(list, "ready", "")).toHaveLength(1);
    expect(filterExportsList(list, "issues", "")).toHaveLength(2);
    expect(filterExportsList(list, "all", "hades")).toHaveLength(2);
    expect(filterExportsList(list, "all", "falhou")).toHaveLength(1);
  });
});
