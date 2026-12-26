import { useState } from "react";
import { LockIcon, MoreHorizontalIcon } from "lucide-react";
import { api, type ActiveSession, type BranchView } from "northstack";
import { toast } from "sonner";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { formatCount, formatDateTime, formatDuration, formatMs, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { ConfirmDialog } from "./confirm-dialog";
import { LiveBadge } from "./live-badge";
import { COLUMN_HEAD, Section } from "./section";
import { TimeAgo } from "./time";

const POLL_MS = 2_000;

/** Kvist's own connections, for the SQL editor and the table browser. */
const DASHBOARD_APP = "kvist-dashboard";

type Pending = { action: "cancel" | "terminate"; session: ActiveSession };

/** Who is connected right now, and what they run. */
export function SessionsPanel({ view }: { view: BranchView }) {
  const { id: branchId, projectId, slug } = view.branch;
  const { sessions, maxConnections } = api.observability.sessions.useQuery(
    { projectId, branchId },
    { refetchInterval: POLL_MS },
  );
  // Kept while the dialog closes, so that its text doesn't change.
  const [pending, setPending] = useState<Pending | null>(null);
  const [open, setOpen] = useState(false);

  const cancel = api.observability.cancelQuery.useMutation({
    onSuccess: ({ cancelled }, { pid }) => {
      setOpen(false);
      if (cancelled) toast.success(`Canceled the query of session ${pid}`);
      else toast.info(`Session ${pid} had already finished that query`);
    },
  });
  const terminate = api.observability.terminateSession.useMutation({
    onSuccess: (_, { pid }) => {
      setOpen(false);
      toast.success(`Ended session ${pid}`);
    },
  });

  function ask(action: Pending["action"], session: ActiveSession) {
    cancel.reset();
    terminate.reset();
    setPending({ action, session });
    setOpen(true);
  }

  const busy = sessions.filter((s) => s.state === "active").length;
  // Running first, then transactions that were left open.
  const sorted = [...sessions].sort(
    (a, b) => rank(a) - rank(b) || Number(b.durationMs) - Number(a.durationMs),
  );

  return (
    <Section
      title="Live sessions"
      description={
        sessions.length > 0
          ? `${plural(sessions.length, "session")}, ${formatCount(busy)} running a query. The proxy allows ${formatCount(maxConnections)} for each branch.`
          : `The proxy allows ${plural(maxConnections, "session")} for each branch.`
      }
      actions={<LiveBadge title={`Updates every ${POLL_MS / 1000} seconds`} />}
    >
      {sorted.length === 0 ? (
        <p className="px-4 py-6 text-sm text-muted-foreground">
          Nobody is connected to {slug}. Sessions show up here as soon as a client connects.
        </p>
      ) : (
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead className={cn(COLUMN_HEAD, "pl-4")}>State</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "text-right")}>For</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "w-full")}>Query</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "hidden md:table-cell")}>Client</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "hidden lg:table-cell")}>Role</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "hidden lg:table-cell")}>Connected</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "hidden text-right sm:table-cell")}>PID</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "pr-2")}>
                <span className="sr-only">Actions</span>
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {sorted.map((session) => (
              <SessionRow key={session.pid} session={session} onAsk={ask} />
            ))}
          </TableBody>
        </Table>
      )}
      <ConfirmDialog
        open={open}
        onOpenChange={setOpen}
        title={
          pending?.action === "cancel"
            ? `Cancel the query of session ${pending.session.pid}?`
            : `End session ${pending?.session.pid}?`
        }
        description={
          pending ? (
            <>
              <p>
                {pending.action === "cancel"
                  ? "The client gets an error, and stays connected. An open transaction has to be rolled back."
                  : "The client is disconnected. Changes that it hasn't committed are lost."}
              </p>
              {pending.session.query ? (
                <code className="max-h-40 overflow-auto rounded-md border bg-muted/40 p-2 font-mono text-xs break-words whitespace-pre-wrap text-foreground">
                  {pending.session.query}
                </code>
              ) : null}
            </>
          ) : null
        }
        confirmLabel={pending?.action === "cancel" ? "Cancel query" : "End session"}
        pendingLabel={pending?.action === "cancel" ? "Canceling…" : "Ending…"}
        destructive
        pending={cancel.isPending || terminate.isPending}
        error={(cancel.error ?? terminate.error)?.message}
        onConfirm={() => {
          if (!pending) return;
          const { pid, querySeq } = pending.session;
          if (pending.action === "cancel") cancel.mutate({ projectId, branchId, pid, querySeq });
          else terminate.mutate({ projectId, branchId, pid });
        }}
      />
    </Section>
  );
}

function rank({ state }: ActiveSession): number {
  if (state === "active") return 0;
  return state === "idle" ? 2 : 1;
}

function SessionRow({
  session,
  onAsk,
}: {
  session: ActiveSession;
  onAsk: (action: Pending["action"], session: ActiveSession) => void;
}) {
  const isActive = session.state === "active";
  const client = session.applicationName === DASHBOARD_APP ? "Kvist dashboard" : session.applicationName;
  return (
    <TableRow className="[&>td]:text-xs">
      <TableCell className="pl-4">
        <span className="flex items-center gap-1.5">
          <Badge variant="outline" className={cn("font-normal", sessionTone(session.state))}>
            {session.state}
          </Badge>
          {session.waitingForLock ? (
            <span
              className="flex items-center gap-1 text-warn"
              title="Waits for a lock that another session holds"
            >
              <LockIcon aria-hidden="true" className="size-3" />
              <span className="hidden xl:inline">waiting</span>
              <span className="sr-only xl:hidden">waiting for a lock</span>
            </span>
          ) : null}
        </span>
      </TableCell>
      <TableCell className="text-right font-mono tabular-nums">{elapsed(session.durationMs)}</TableCell>
      <TableCell className="w-full max-w-0 min-w-32">
        {session.query ? (
          <code
            className={cn("block truncate font-mono", !isActive && "text-muted-foreground")}
            title={isActive ? session.query : `Last query: ${session.query}`}
          >
            {session.query}
          </code>
        ) : (
          <span className="text-muted-foreground">No query yet</span>
        )}
      </TableCell>
      <TableCell className="hidden max-w-48 truncate md:table-cell">
        {client || <span className="text-muted-foreground">Unnamed</span>}
        {session.clientAddr ? (
          <span className="block truncate font-mono text-muted-foreground">{session.clientAddr}</span>
        ) : null}
      </TableCell>
      <TableCell className="hidden font-mono lg:table-cell">
        {session.username}
        <span className="text-muted-foreground"> / {session.database}</span>
      </TableCell>
      <TableCell
        className="hidden whitespace-nowrap text-muted-foreground tabular-nums lg:table-cell"
        title={formatDateTime(session.connectedAt)}
      >
        <TimeAgo iso={session.connectedAt} />
      </TableCell>
      <TableCell className="hidden text-right font-mono text-muted-foreground tabular-nums sm:table-cell">
        {session.pid}
      </TableCell>
      <TableCell className="py-1 pr-2">
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button variant="ghost" size="icon-sm" aria-label={`Actions for session ${session.pid}`}>
              <MoreHorizontalIcon />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            <DropdownMenuItem disabled={!isActive} onSelect={() => onAsk("cancel", session)}>
              Cancel query…
            </DropdownMenuItem>
            <DropdownMenuItem variant="destructive" onSelect={() => onAsk("terminate", session)}>
              End session…
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      </TableCell>
    </TableRow>
  );
}

/** Seconds are precise enough for something that keeps growing. */
function elapsed(ms: number): string {
  return ms < 1_000 ? formatMs(ms) : formatDuration(ms / 1_000);
}

function sessionTone(state: string): string {
  // A transaction that is left open holds its locks.
  if (state.startsWith("idle in transaction")) return "border-warn/25 bg-warn/10 text-warn";
  if (state === "active") return "border-live/25 bg-live/10 text-live";
  return "text-muted-foreground";
}
