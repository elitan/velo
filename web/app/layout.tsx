import "@fontsource-variable/geist";
import "@fontsource-variable/geist-mono";
import "./styles.css";
import { Suspense } from "react";
import type { LayoutProps } from "northstack";
import { Toaster } from "sonner";
import { TooltipProvider } from "@/components/ui/tooltip";
import { AppShell } from "@/components/kvist/app-shell";
import { DialogProvider } from "@/components/kvist/dialogs";
import LoadingPage from "./loading";

export default function RootLayout({ children }: LayoutProps) {
  return (
    <TooltipProvider delayDuration={200}>
      <DialogProvider>
        <AppShell>
          <Suspense fallback={<LoadingPage />}>{children}</Suspense>
        </AppShell>
      </DialogProvider>
      <Toaster
        theme="dark"
        position="bottom-right"
        toastOptions={{
          classNames: {
            toast: "!rounded-lg !border-border !bg-popover !text-popover-foreground !font-sans",
            description: "!text-muted-foreground tabular-nums",
            success: "[&_[data-icon]]:!text-live",
            error: "[&_[data-icon]]:!text-destructive",
          },
        }}
      />
    </TooltipProvider>
  );
}
