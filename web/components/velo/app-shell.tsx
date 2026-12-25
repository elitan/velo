import { Suspense, useEffect, useState, type ReactNode } from "react";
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
import { VeloMark } from "./brand";
import { CommandPaletteProvider } from "./command-palette";
import { Sidebar } from "./sidebar";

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
  const pathname = usePathname();
  const status = api.system.authStatus.useQuery(null);

  useEffect(() => {
    if (status.authRequired && !status.signedIn && pathname !== "/login") {
      const next = pathname && pathname !== "/" ? `?next=${encodeURIComponent(pathname)}` : "";
      navigate(`/login${next}`);
    }
  }, [status.authRequired, status.signedIn, pathname]);

  if (status.authRequired && !status.signedIn) {
    return null;
  }

  return (
    <CommandPaletteProvider>
      <div className="min-h-dvh lg:grid lg:grid-cols-[16rem_minmax(0,1fr)]">
        <aside className="sticky top-0 hidden h-dvh border-r lg:block">
          <Sidebar />
        </aside>
        <div className="min-w-0">
          <MobileBar />
          {children}
        </div>
      </div>
    </CommandPaletteProvider>
  );
}

function MobileBar() {
  const [open, setOpen] = useState(false);
  const pathname = usePathname();
  useEffect(() => setOpen(false), [pathname]);

  return (
    <div className="sticky top-0 z-30 flex h-14 items-center gap-2 border-b bg-sidebar px-3 lg:hidden">
      <Sheet open={open} onOpenChange={setOpen}>
        <SheetTrigger asChild>
          <Button variant="ghost" size="icon" aria-label="Open navigation">
            <MenuIcon />
          </Button>
        </SheetTrigger>
        <SheetContent side="left" className="w-64 gap-0 p-0">
          <SheetTitle className="sr-only">Navigation</SheetTitle>
          <SheetDescription className="sr-only">Projects, pages and branches</SheetDescription>
          <Sidebar />
        </SheetContent>
      </Sheet>
      <a href="/" className="flex items-center gap-2 font-semibold tracking-tight">
        <VeloMark className="size-5" />
        Velo
      </a>
    </div>
  );
}
