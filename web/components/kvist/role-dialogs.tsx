import { useState, type FormEvent, type ReactNode } from "react";
import {
  api,
  type BranchConnectionInfo,
  type BranchView,
  type CreateRoleOutput,
} from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { FormError } from "./confirm-dialog";
import { CopyButton } from "./copy-button";

/** Postgres cuts longer names off silently. */
const MAX_NAME_BYTES = 63;

function nameProblem(name: string, taken: string[], what: string): string | undefined {
  if (taken.includes(name)) return `A ${what} named ${name} already exists.`;
  if (new TextEncoder().encode(name).length > MAX_NAME_BYTES) {
    return `Postgres allows ${MAX_NAME_BYTES} bytes at most.`;
  }
  if (what === "role" && name.startsWith("pg_")) return "Names starting with pg_ are reserved.";
  return undefined;
}

type FormProps = {
  title: string;
  description: string;
  what: "role" | "database";
  placeholder: string;
  taken: string[];
  isPending: boolean;
  error?: string;
  onSubmit: (name: string) => void;
  onClose: () => void;
  children: ReactNode;
};

/** The shared shell of both "New" dialogs: a checked name, extra fields, two buttons. */
function NameForm({
  title,
  description,
  what,
  placeholder,
  taken,
  isPending,
  error,
  onSubmit,
  onClose,
  children,
}: FormProps) {
  const [raw, setRaw] = useState("");
  const name = raw.trim();
  // The new name joins the list just before this dialog closes.
  const problem = isPending ? undefined : nameProblem(name, taken, what);
  const id = `new-${what}-name`;

  function submit(event: FormEvent) {
    event.preventDefault();
    if (name && !problem) onSubmit(name);
  }

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="sm:max-w-md">
        <form onSubmit={submit} className="flex min-w-0 flex-col gap-5">
          <DialogHeader>
            <DialogTitle className="text-base">{title}</DialogTitle>
            <DialogDescription>{description}</DialogDescription>
          </DialogHeader>
          <div className="flex flex-col gap-2">
            <Label htmlFor={id}>Name</Label>
            <Input
              id={id}
              value={raw}
              onChange={(event) => setRaw(event.target.value)}
              placeholder={placeholder}
              autoComplete="off"
              autoCapitalize="off"
              spellCheck={false}
              aria-invalid={problem !== undefined}
              aria-describedby={problem ? `${id}-problem` : undefined}
              className="font-mono"
              autoFocus
              required
            />
            {problem ? (
              <p id={`${id}-problem`} role="alert" className="text-xs text-destructive">
                {problem}
              </p>
            ) : null}
          </div>
          {children}
          <FormError message={error} />
          <DialogFooter>
            <Button type="button" variant="outline" size="sm" onClick={onClose}>
              Cancel
            </Button>
            <Button
              type="submit"
              size="sm"
              disabled={isPending || name === "" || problem !== undefined}
            >
              {isPending ? "Creating…" : `Create ${what}`}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

export function NewRoleDialog({
  view,
  taken,
  onClose,
  onCreated,
}: {
  view: BranchView;
  taken: string[];
  onClose: () => void;
  onCreated: (created: CreateRoleOutput) => void;
}) {
  const [superuser, setSuperuser] = useState(false);
  const create = api.observability.createRole.useMutation({ onSuccess: onCreated });
  return (
    <NameForm
      title={`New role on ${view.branch.slug}`}
      description="It can sign in and create databases. Kvist makes a password and shows it once."
      what="role"
      placeholder="app_user"
      taken={taken}
      isPending={create.isPending}
      error={create.error?.message}
      onSubmit={(name) => create.mutate({ branchId: view.branch.id, name, superuser })}
      onClose={onClose}
    >
      <div className="flex items-start justify-between gap-4">
        <div>
          <Label htmlFor="new-role-superuser">Superuser</Label>
          <p id="new-role-superuser-hint" className="mt-1 text-xs text-muted-foreground">
            Skips every permission check. Leave this off for apps.
          </p>
        </div>
        <Switch
          id="new-role-superuser"
          aria-describedby="new-role-superuser-hint"
          checked={superuser}
          onCheckedChange={setSuperuser}
        />
      </div>
    </NameForm>
  );
}

export function NewDatabaseDialog({
  view,
  taken,
  owners,
  onClose,
}: {
  view: BranchView;
  taken: string[];
  owners: string[];
  onClose: () => void;
}) {
  const [owner, setOwner] = useState("postgres");
  const create = api.observability.createDatabase.useMutation({
    onSuccess: ({ name }) => {
      onClose();
      toast.success(`Created database ${name}`);
    },
  });
  return (
    <NameForm
      title={`New database on ${view.branch.slug}`}
      description="An empty database next to the ones already on this branch."
      what="database"
      placeholder="analytics"
      taken={taken}
      isPending={create.isPending}
      error={create.error?.message}
      onSubmit={(name) => create.mutate({ branchId: view.branch.id, name, owner })}
      onClose={onClose}
    >
      <div className="flex flex-col gap-2">
        <Label htmlFor="new-database-owner">Owner</Label>
        <Select value={owner} onValueChange={setOwner}>
          <SelectTrigger id="new-database-owner" className="w-full font-mono text-sm">
            <SelectValue />
          </SelectTrigger>
          <SelectContent position="popper">
            {owners.map((name) => (
              <SelectItem key={name} value={name} className="font-mono">
                {name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
    </NameForm>
  );
}

export type RoleSecret = CreateRoleOutput & { isNew: boolean };

/**
 * The server puts names in the URI as they are. Encode the user part, so names
 * with spaces and routes like `project/branch` survive every Postgres client.
 */
function encodedUri({ name, password, connectionUri }: RoleSecret, routeKey: string): string {
  const user = encodeURIComponent(`${name}@${routeKey}`);
  const host = connectionUri.slice(connectionUri.lastIndexOf("@"));
  return `postgresql://${user}:${encodeURIComponent(password)}${host}`;
}

/** Shown once, so a stray click outside must not close it. */
export function RoleSecretDialog({
  secret,
  connection,
  onClose,
}: {
  secret: RoleSecret;
  connection: BranchConnectionInfo;
  onClose: () => void;
}) {
  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent
        className="sm:max-w-lg"
        showCloseButton={false}
        onInteractOutside={(event) => event.preventDefault()}
        onEscapeKeyDown={(event) => event.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle className="text-base">
            {secret.isNew ? `Created ${secret.name}` : `New password for ${secret.name}`}
          </DialogTitle>
          <DialogDescription>
            Copy it now. Kvist doesn't keep the password, so this is the only time you see it.
          </DialogDescription>
        </DialogHeader>
        <SecretValue label="Password" value={secret.password} />
        <SecretValue label="Connection string" value={encodedUri(secret, connection.routeKey)} />
        <DialogFooter>
          <Button size="sm" onClick={onClose}>
            I saved it
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function SecretValue({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex min-w-0 flex-col gap-2">
      <p className="text-sm font-medium">{label}</p>
      <div className="flex min-w-0 items-start gap-2">
        <code className="min-w-0 flex-1 rounded-md border bg-card px-3 py-1.5 font-mono text-[0.8125rem] leading-relaxed break-all select-all">
          {value}
        </code>
        <CopyButton value={value} label={label.toLowerCase()} className="h-9">
          Copy
        </CopyButton>
      </div>
    </div>
  );
}
