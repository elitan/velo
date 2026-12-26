import { useState, type FormEvent } from "react";
import { KeyRoundIcon } from "lucide-react";
import { api, type ApiKey, type CreateApiKeyOutput } from "northstack";
import { toast } from "sonner";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { formatDateTime } from "@/lib/format";
import { cn } from "@/lib/utils";
import { ConfirmDialog, FormError } from "./confirm-dialog";
import { CopyButton } from "./copy-button";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { COLUMN_HEAD, Section } from "./section";
import { TimeAgo } from "./time";

export function ApiKeysSection() {
  const [created, setCreated] = useState<CreateApiKeyOutput>();
  return (
    <Section
      title="API keys"
      description="Bearer tokens for the REST API, CI jobs and agents."
    >
      <CreateKeyForm onCreated={setCreated} />
      {created ? (
        <NewSecret created={created} onDismiss={() => setCreated(undefined)} />
      ) : null}
      <PanelBoundary fallback={<SkeletonRows rows={2} />}>
        <KeyTable
          onRevoked={(id) => setCreated((prev) => (prev?.key.id === id ? undefined : prev))}
        />
      </PanelBoundary>
    </Section>
  );
}

function CreateKeyForm({ onCreated }: { onCreated: (created: CreateApiKeyOutput) => void }) {
  const [name, setName] = useState("");
  const create = api.apiKeys.create.useMutation({
    onSuccess: (output) => {
      setName("");
      onCreated(output);
    },
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    create.mutate({ name: name.trim() });
  }

  return (
    <form onSubmit={submit} className="flex flex-col gap-3 border-b p-4">
      <Label htmlFor="key-name">New key</Label>
      <div className="flex max-w-lg gap-2">
        <Input
          id="key-name"
          value={name}
          onChange={(event) => setName(event.target.value)}
          placeholder="Name, for example github-actions"
          maxLength={80}
          autoComplete="off"
          className="h-8"
          required
        />
        <Button type="submit" size="sm" disabled={create.isPending || name.trim() === ""}>
          {create.isPending ? "Creating…" : "Create key"}
        </Button>
      </div>
      <FormError message={create.error?.message} />
    </form>
  );
}

function NewSecret({
  created,
  onDismiss,
}: {
  created: CreateApiKeyOutput;
  onDismiss: () => void;
}) {
  return (
    <div role="status" className="border-b bg-warn/[0.06] p-4">
      <p className="flex items-center gap-2 text-sm font-medium">
        <KeyRoundIcon className="size-4 text-warn" />
        Copy {created.key.name} now
      </p>
      <p className="mt-1 text-xs text-muted-foreground">
        Kvist stores only a hash, so this key is shown once.
      </p>
      <div className="mt-3 flex flex-wrap items-center gap-2">
        <code className="min-w-0 rounded-md border bg-background px-3 py-1.5 font-mono text-[0.8125rem] break-all select-all">
          {created.token}
        </code>
        <CopyButton value={created.token} label="API key">
          Copy key
        </CopyButton>
        <Button type="button" variant="ghost" size="sm" onClick={onDismiss}>
          I saved it
        </Button>
      </div>
    </div>
  );
}

function KeyTable({ onRevoked }: { onRevoked: (id: string) => void }) {
  const { keys, allowOpenApi } = api.apiKeys.list.useQuery(null);
  const [revoking, setRevoking] = useState<ApiKey>();
  const [open, setOpen] = useState(false);
  const activeCount = keys.filter((key) => key.revokedAt === null).length;
  const revoke = api.apiKeys.revoke.useMutation({
    onSuccess: (_output, { id }) => {
      setOpen(false);
      onRevoked(id);
      toast.success(`Revoked ${revoking?.name ?? "key"}`);
    },
  });

  return (
    <>
      {activeCount === 0 ? (
        allowOpenApi ? (
          <p className="px-4 py-3 text-sm text-warn">
            No active keys, and{" "}
            <code className="font-mono text-xs">KVIST_ALLOW_OPEN_API</code> is enabled, so the REST
            API accepts unauthenticated requests. Create a key to require one.
          </p>
        ) : (
          <p className="px-4 py-3 text-sm text-muted-foreground">
            No active keys yet. The REST API rejects all requests until you create a key.
          </p>
        )
      ) : null}
      {keys.length > 0 ? (
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead className={cn(COLUMN_HEAD, "pl-4")}>Name</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "hidden sm:table-cell")}>Key</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "hidden md:table-cell")}>Created</TableHead>
              <TableHead className={COLUMN_HEAD}>Last used</TableHead>
              <TableHead className="w-0">
                <span className="sr-only">Actions</span>
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {keys.map((key) => (
              <TableRow key={key.id} className={cn("h-12", key.revokedAt && "text-muted-foreground")}>
                <TableCell className="max-w-0 min-w-32 truncate pl-4 font-medium" title={key.name}>
                  {key.name}
                </TableCell>
                <TableCell className="hidden font-mono text-xs sm:table-cell">{key.keyPrefix}…</TableCell>
                <TableCell className="hidden text-xs text-muted-foreground md:table-cell">
                  <TimeAgo iso={key.createdAt} />
                </TableCell>
                <TableCell className="text-xs text-muted-foreground">
                  {key.lastUsedAt ? <TimeAgo iso={key.lastUsedAt} /> : "Never"}
                </TableCell>
                <TableCell className="pr-4 text-right">
                  {key.revokedAt ? (
                    <Badge
                      variant="outline"
                      className="text-muted-foreground"
                      title={formatDateTime(key.revokedAt)}
                    >
                      Revoked
                    </Badge>
                  ) : (
                    <Button
                      variant="ghost"
                      size="xs"
                      className="font-normal text-muted-foreground hover:text-destructive"
                      aria-label={`Revoke ${key.name}`}
                      onClick={() => {
                        revoke.reset();
                        setRevoking(key);
                        setOpen(true);
                      }}
                    >
                      Revoke
                    </Button>
                  )}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      ) : null}
      <ConfirmDialog
        open={open}
        onOpenChange={setOpen}
        title={`Revoke ${revoking?.name ?? "key"}?`}
        description={
          <>
            <p>Anything using this key stops working right away. This can't be undone.</p>
            {activeCount === 1 ? (
              <p className="text-warn">
                {allowOpenApi
                  ? "This is the last active key. Because KVIST_ALLOW_OPEN_API is enabled, the REST API will accept unauthenticated requests without one."
                  : "This is the last active key. Without one, the REST API will reject all requests until you create a new key."}
              </p>
            ) : null}
          </>
        }
        confirmLabel="Revoke key"
        pendingLabel="Revoking…"
        destructive
        pending={revoke.isPending}
        error={revoke.error?.message}
        onConfirm={() => revoking && revoke.mutate({ id: revoking.id })}
      />
    </>
  );
}
