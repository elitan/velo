import { useState, type FormEvent, type ReactNode } from "react";
import { KeyRoundIcon } from "lucide-react";
import { api, type ApiKey, type ApiKeyRole, type CreateApiKeyOutput } from "northstack";
import { toast } from "sonner";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { formatDateTime, formatDuration } from "@/lib/format";
import { cn } from "@/lib/utils";
import { ConfirmDialog, FormError } from "./confirm-dialog";
import { CopyButton } from "./copy-button";
import { PanelBoundary, SkeletonRows } from "./panel-boundary";
import { COLUMN_HEAD, Section } from "./section";
import { TimeAgo, useNow } from "./time";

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

const ROLES: Record<ApiKeyRole, { label: string; about: string }> = {
  read: { label: "Read", about: "See branches and run SQL that only reads" },
  write: { label: "Write", about: "Also create, change, merge and delete branches" },
  admin: { label: "Admin", about: "Also change branch protection and delete projects" },
};

const LIFETIMES = [
  { value: "1", label: "In 1 day" },
  { value: "30", label: "In 30 days" },
  { value: "90", label: "In 90 days" },
  { value: "365", label: "In 1 year" },
];

// Radix reserves the empty string.
const ANY = "any";

const NEW_KEY = { name: "", role: "write" as ApiKeyRole, project: ANY, prefix: "", days: "90" };

function CreateKeyForm({ onCreated }: { onCreated: (created: CreateApiKeyOutput) => void }) {
  const [form, setForm] = useState(NEW_KEY);
  const create = api.apiKeys.create.useMutation({
    onSuccess: (output) => {
      setForm(NEW_KEY);
      onCreated(output);
    },
  });

  function set(change: Partial<typeof NEW_KEY>) {
    setForm((prev) => ({ ...prev, ...change }));
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    const prefix = form.prefix.trim();
    create.mutate({
      name: form.name.trim(),
      role: form.role,
      ...(form.project === ANY ? {} : { projectId: form.project }),
      ...(prefix === "" ? {} : { branchPrefix: prefix }),
      ...(form.days === ANY
        ? {}
        : { expiresAt: new Date(Date.now() + Number(form.days) * 86_400_000).toISOString() }),
    });
  }

  return (
    <form onSubmit={submit} className="flex flex-col gap-4 border-b p-4">
      <div className="grid max-w-3xl gap-4 sm:grid-cols-2">
        <Field id="key-name" label="New key">
          <Input
            id="key-name"
            value={form.name}
            onChange={(event) => set({ name: event.target.value })}
            placeholder="Name, for example github-actions"
            maxLength={80}
            autoComplete="off"
            className="h-8"
            required
          />
        </Field>
        <Field id="key-role" label="Role" hint={ROLES[form.role].about}>
          <Select value={form.role} onValueChange={(role) => set({ role: role as ApiKeyRole })}>
            <SelectTrigger id="key-role" size="sm" className="w-full">
              <SelectValue />
            </SelectTrigger>
            <SelectContent position="popper">
              {Object.entries(ROLES).map(([value, { label }]) => (
                <SelectItem key={value} value={value}>
                  {label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </Field>
        <Field id="key-project" label="Project">
          <PanelBoundary fallback={<Skeleton className="h-8 w-full" />} className="p-0">
            <ProjectSelect value={form.project} onChange={(project) => set({ project })} />
          </PanelBoundary>
        </Field>
        <Field
          id="key-prefix"
          label="Branch prefix"
          hint="Leave empty for all branches. The root branch can always be copied."
        >
          <Input
            id="key-prefix"
            value={form.prefix}
            onChange={(event) => set({ prefix: event.target.value })}
            placeholder="For example agent-"
            maxLength={63}
            autoComplete="off"
            spellCheck={false}
            className="h-8 font-mono text-xs"
          />
        </Field>
        <Field id="key-expiry" label="Expires">
          <Select value={form.days} onValueChange={(days) => set({ days })}>
            <SelectTrigger id="key-expiry" size="sm" className="w-full">
              <SelectValue />
            </SelectTrigger>
            <SelectContent position="popper">
              {LIFETIMES.map(({ value, label }) => (
                <SelectItem key={value} value={value}>
                  {label}
                </SelectItem>
              ))}
              <SelectItem value={ANY}>Never</SelectItem>
            </SelectContent>
          </Select>
        </Field>
      </div>
      <FormError message={create.error?.message} />
      <Button
        type="submit"
        size="sm"
        className="self-start"
        disabled={create.isPending || form.name.trim() === ""}
      >
        {create.isPending ? "Creating…" : "Create key"}
      </Button>
    </form>
  );
}

function Field({
  id,
  label,
  hint,
  children,
}: {
  id: string;
  label: string;
  hint?: string;
  children: ReactNode;
}) {
  return (
    <div className="flex flex-col gap-2">
      <Label htmlFor={id}>{label}</Label>
      {children}
      {hint ? <p className="text-xs text-muted-foreground">{hint}</p> : null}
    </div>
  );
}

function ProjectSelect({ value, onChange }: { value: string; onChange: (value: string) => void }) {
  const { projects } = api.projects.list.useQuery(null);
  return (
    <Select value={value} onValueChange={onChange}>
      <SelectTrigger id="key-project" size="sm" className="w-full">
        <SelectValue />
      </SelectTrigger>
      <SelectContent position="popper">
        <SelectItem value={ANY}>All projects</SelectItem>
        {projects.map(({ project }) => (
          <SelectItem key={project.id} value={project.id}>
            {project.name}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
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
  const { projects } = api.projects.list.useQuery(null);
  const now = useNow();
  const [revoking, setRevoking] = useState<ApiKey>();
  const [open, setOpen] = useState(false);
  const isExpired = (key: ApiKey) => key.expiresAt !== null && Date.parse(key.expiresAt) <= now;
  // Expired keys count here: the server only opens up when every key is revoked.
  const opensUp = allowOpenApi && keys.every((key) => key.revokedAt !== null);
  const activeCount = keys.filter((key) => key.revokedAt === null && !isExpired(key)).length;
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
        opensUp ? (
          <p className="px-4 py-3 text-sm text-warn">
            No active keys, and{" "}
            <code className="font-mono text-xs">KVIST_ALLOW_OPEN_API</code> is enabled, so the REST
            API accepts unauthenticated requests. Create a key to require one.
          </p>
        ) : (
          <p className="px-4 py-3 text-sm text-muted-foreground">
            No active keys. The REST API rejects all requests until you create a key.
          </p>
        )
      ) : null}
      {keys.length > 0 ? (
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead className={cn(COLUMN_HEAD, "pl-4")}>Name</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "hidden sm:table-cell")}>Key</TableHead>
              <TableHead className={COLUMN_HEAD}>Access</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "hidden md:table-cell")}>Expires</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "hidden lg:table-cell")}>Created</TableHead>
              <TableHead className={cn(COLUMN_HEAD, "hidden sm:table-cell")}>Last used</TableHead>
              <TableHead className="w-0">
                <span className="sr-only">Actions</span>
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {keys.map((key) => (
              <TableRow key={key.id} className={cn("h-12", (key.revokedAt || isExpired(key)) && "text-muted-foreground")}>
                <TableCell className="max-w-0 min-w-32 truncate pl-4 font-medium" title={key.name}>
                  {key.name}
                </TableCell>
                <TableCell className="hidden font-mono text-xs sm:table-cell">{key.keyPrefix}…</TableCell>
                <TableCell>
                  <Access
                    apiKey={key}
                    project={projects.find(({ project }) => project.id === key.projectId)?.project.name}
                  />
                </TableCell>
                <TableCell className="hidden text-xs text-muted-foreground md:table-cell">
                  {key.expiresAt === null ? (
                    "Never"
                  ) : (
                    <time dateTime={key.expiresAt} title={formatDateTime(key.expiresAt)}>
                      {isExpired(key)
                        ? "Expired"
                        : `In ${formatDuration((Date.parse(key.expiresAt) - now) / 1000)}`}
                    </time>
                  )}
                </TableCell>
                <TableCell className="hidden text-xs text-muted-foreground lg:table-cell">
                  <TimeAgo iso={key.createdAt} />
                </TableCell>
                <TableCell className="hidden text-xs text-muted-foreground sm:table-cell">
                  {key.lastUsedAt ? <TimeAgo iso={key.lastUsedAt} /> : "Never"}
                </TableCell>
                <TableCell className="pr-4 text-right whitespace-nowrap">
                  {isExpired(key) && !key.revokedAt ? (
                    <Badge
                      variant="outline"
                      className="mr-1 text-muted-foreground"
                      title={key.expiresAt ? formatDateTime(key.expiresAt) : undefined}
                    >
                      Expired
                    </Badge>
                  ) : null}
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
            {activeCount === 1 && revoking && !isExpired(revoking) ? (
              <p className="text-warn">
                {allowOpenApi && keys.filter((key) => key.revokedAt === null).length === 1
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

/** What a key can do, and where: `Write` with `App` and `agent-*` below it. */
function Access({ apiKey, project }: { apiKey: ApiKey; project?: string }) {
  const { label, about } = ROLES[apiKey.role];
  return (
    <div className="flex flex-col items-start gap-0.5 text-xs">
      <span title={about}>{label}</span>
      <span className="text-muted-foreground">
        {apiKey.projectId === null ? "All projects" : (project ?? "One project")}
        {apiKey.branchPrefix === null ? null : (
          <>
            {" · "}
            <span className="font-mono">{apiKey.branchPrefix}*</span>
          </>
        )}
      </span>
    </div>
  );
}
