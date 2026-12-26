import { Suspense, useEffect, useRef, useState, type MouseEvent, type ReactNode } from "react";
import { MenuIcon } from "lucide-react";
import { api, navigate, usePathname } from "northstack";
import { Button } from "@/components/ui/button";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetTitle,
  SheetTrigger,
} from "@/components/ui/sheet";
import { KvistMark } from "./brand";
import { CommandIconButton, CommandPaletteProvider } from "./command-palette";
import { Sidebar } from "./sidebar";
import { useStreamGate } from "./use-live";
import { useCommitSync } from "./use-native-engine";

/** The persistent frame: sidebar on desktop, drawer on small screens. */
export function AppShell({ children }: { children: ReactNode }) {
  const pathname = usePathname();
  if (pathname === "/login") {
    return <>{children}</>;
  }

  return (
    <Suspense fallback={<div className="min-h-dvh bg-background" />}>
      <AuthGate>{children}</AuthGate>
    </Suspense>
  );
}

function AuthGate({ children }: { children: ReactNode }) {
  const contentRef = useRef<HTMLDivElement>(null);
  const pathname = usePathname();
  const status = api.system.authStatus.useQuery(null);

  useEffect(() => {
    if (status.authRequired && !status.signedIn && pathname !== "/login") {
      // With the search: it holds the open tab, table and filters.
      const here = location.pathname + location.search;
      navigate(here === "/" ? "/login" : `/login?next=${encodeURIComponent(here)}`, { replace: true });
    }
  }, [status.authRequired, status.signedIn, pathname]);

  if (status.authRequired && !status.signedIn) {
    return null;
  }
  return (
    <CommandPaletteProvider>
      <CommitSync />
      <button
        type="button"
        onClick={() => contentRef.current?.focus()}
        className="sr-only z-50 rounded-md bg-primary px-3 text-sm font-medium text-primary-foreground outline-none focus:not-sr-only focus:fixed focus:top-2 focus:left-2 focus:h-9 focus:px-3 focus:ring-[3px] focus:ring-ring/50"
      >
        Skip to content
      </button>
      <div className="min-h-dvh lg:grid lg:grid-cols-[16rem_minmax(0,1fr)]">
        <aside className="sticky top-0 hidden h-dvh border-r lg:block">
          <Sidebar />
        </aside>
        <div className="min-w-0">
          <MobileBar />
          <div ref={contentRef} tabIndex={-1} className="outline-none">
            {children}
          </div>
        </div>
      </div>
    </CommandPaletteProvider>
  );
}

/** Its own component, so it only runs once somebody is signed in. */
function CommitSync() {
  useStreamGate();
  useCommitSync();
  return null;
}

function MobileBar() {
  const [open, setOpen] = useState(false);
  const pathname = usePathname();
  useEffect(() => setOpen(false), [pathname]);

  // Switching project only changes the query string, and tapping the current
  // page changes nothing. Both should still put the drawer away.
  function closeOnLink(event: MouseEvent) {
    if (event.target instanceof Element && event.target.closest("a")) setOpen(false);
  }

  return (
    <div className="sticky top-0 z-30 flex h-14 items-center gap-2 border-b bg-sidebar px-3 lg:hidden">
      <Sheet open={open} onOpenChange={setOpen}>
        <SheetTrigger asChild>
          <Button variant="ghost" size="icon" aria-label="Open navigation">
            <MenuIcon />
          </Button>
        </SheetTrigger>
        <SheetContent side="left" className="w-72 gap-0 p-0" onClick={closeOnLink}>
          <SheetTitle className="sr-only">Navigation</SheetTitle>
          <SheetDescription className="sr-only">Projects, pages and branches</SheetDescription>
          <Sidebar />
        </SheetContent>
      </Sheet>
      <a href="/" className="flex items-center gap-2 font-semibold tracking-tight">
        <KvistMark className="size-5" />
        Kvist
      </a>
      <CommandIconButton className="ml-auto" />
    </div>
  );
}
