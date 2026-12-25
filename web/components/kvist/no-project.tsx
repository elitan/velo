import type { ReactNode } from "react";
import { PlusIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { KvistMark } from "./brand";
import { useOpenDialog } from "./dialogs";

/** What a project page shows before there is a project. */
export function NoProject({
  heading: Heading = "h2",
  children,
}: {
  heading?: "h1" | "h2";
  children: ReactNode;
}) {
  const openDialog = useOpenDialog();
  return (
    <div className="flex flex-col items-center gap-6 rounded-lg border bg-card px-6 py-16 text-center sm:py-24">
      <KvistMark className="size-10" />
      <div className="max-w-md">
        <Heading className="text-xl font-semibold tracking-tight">Create your first project</Heading>
        <p className="mt-2 text-sm text-balance text-muted-foreground">{children}</p>
      </div>
      <Button onClick={() => openDialog({ kind: "new-project" })}>
        <PlusIcon />
        New project
      </Button>
    </div>
  );
}
