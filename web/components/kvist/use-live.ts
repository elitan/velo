import { useEffect, useSyncExternalStore } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { useRealtime, type RealtimeStatus } from "northstack";
import { refetchAfterAbsence } from "@/lib/commit-refetch";
import { streamGate } from "@/lib/stream-gate";

const isVisible = () => document.visibilityState === "visible";
const gate = streamGate(isVisible());

/**
 * `useRealtime` for this app. Always use this one: a single `useRealtime` keeps the
 * stream open in hidden tabs, and six of those block every request, see `streamGate`.
 */
export function useLive<T = unknown>(event?: string, onEvent?: (data: T) => void): RealtimeStatus {
  const enabled = useSyncExternalStore(gate.subscribe, gate.isOpen);
  const status = useRealtime<T>(event ?? "", (data) => onEvent?.(data), { enabled });
  // Idle is the time between two attempts, or a hidden tab.
  return status === "idle" ? "connecting" : status;
}

/** Opens and closes the stream for all of the above. Mounted once, in the shell. */
export function useStreamGate() {
  const client = useQueryClient();
  const enabled = useSyncExternalStore(gate.subscribe, gate.isOpen);
  const status = useRealtime({ enabled });

  useEffect(() => {
    const update = () => gate.setVisible(isVisible());
    update();
    document.addEventListener("visibilitychange", update);
    return () => {
      document.removeEventListener("visibilitychange", update);
      gate.stop();
    };
  }, []);
  useEffect(() => {
    const change = gate.setStatus(status);
    if (change === "back") void refetchAfterAbsence(client);
    if (change === "refused") {
      // Maybe because somebody signed out in another tab. Then the shell shows the login page.
      void client.invalidateQueries({ queryKey: ["system", "authStatus"] });
    }
  }, [client, status]);
}
