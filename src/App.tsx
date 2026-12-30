import { useState } from "react";
import type { AppTab } from "./bridge/types";
import { TopBar } from "./components/TopBar";
import { ExportsTab } from "./exports/ExportsTab";
import { useIzanagiState } from "./hooks/useIzanagiState";
import { SettingsTab } from "./settings/SettingsTab";
import { TimelineWorkspace } from "./timeline/TimelineWorkspace";

export function App() {
  const [activeTab, setActiveTab] = useState<AppTab>("timeline");
  const {
    state,
    refreshSnapshot,
    refreshExports,
    toggleRecording,
    triggerSaveLast30s,
    triggerSendToTray,
    dismissFeedback,
    notifyFeedback,
  } = useIzanagiState();

  return (
    <div className="flex h-screen w-screen flex-col overflow-hidden bg-bg-base text-text-primary">
      <TopBar
        activeTab={activeTab}
        onSelectTab={setActiveTab}
        snapshot={state.snapshot}
        runtimeAvailable={state.runtimeAvailable}
        pendingAction={state.pendingAction}
        feedback={state.feedback}
        onToggleRecording={() => void toggleRecording()}
        onSaveLast30s={() => void triggerSaveLast30s()}
        onSendToTray={() => void triggerSendToTray()}
        onDismissFeedback={dismissFeedback}
      />

      {activeTab === "timeline" && (
        <TimelineWorkspace
          snapshot={state.snapshot}
          runtimeAvailable={state.runtimeAvailable}
          reconcileVersion={state.reconcileVersion}
          storageGenerationVersion={state.storageGenerationVersion}
          lastSealedSegment={state.lastSealedSegment}
          onExportTriggered={() => void refreshExports()}
          onNotify={notifyFeedback}
        />
      )}

      {activeTab === "exports" && (
        <ExportsTab
          exportsList={state.recentExports}
          exportRoot={state.snapshot?.exportRoot ?? ""}
          onRefresh={() => void refreshExports()}
          onNotify={notifyFeedback}
        />
      )}

      {activeTab === "settings" && (
        <SettingsTab
          snapshot={state.snapshot}
          configChangedVersion={state.configChangedVersion}
          onRefreshSnapshot={refreshSnapshot}
          onNotify={notifyFeedback}
        />
      )}
    </div>
  );
}

export default App;
