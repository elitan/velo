import { Suspense, useEffect, useState, type FormEvent } from "react";
import { LockIcon, ShieldCheckIcon } from "lucide-react";
import { api, navigate, refresh } from "northstack";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { KvistMark } from "@/components/kvist/brand";
import { FormError } from "@/components/kvist/confirm-dialog";
import LoadingPage from "../loading";

export default function LoginPage() {
  return (
    <Suspense fallback={<LoadingPage />}>
      <LoginBody />
    </Suspense>
  );
}

function LoginBody() {
  const status = api.system.authStatus.useQuery(null);
  const [email, setEmail] = useState("");
  const [name, setName] = useState("");
  const [password, setPassword] = useState("");

  const nextPath =
    typeof window !== "undefined"
      ? new URLSearchParams(window.location.search).get("next") || "/"
      : "/";

  useEffect(() => {
    if (!status.authRequired || status.signedIn) {
      navigate(nextPath.startsWith("/") ? nextPath : "/");
    }
  }, [status.authRequired, status.signedIn, nextPath]);

  const login = api.auth.login.useMutation({
    onSuccess: async () => {
      await refresh();
      navigate(nextPath.startsWith("/") ? nextPath : "/");
    },
  });

  const setup = api.system.setupAdmin.useMutation({
    onSuccess: () => {
      toast.success("Administrator account created");
      login.mutate({ email: email.trim(), password });
    },
  });

  if (!status.authRequired || status.signedIn) {
    return null;
  }

  const isFirstRun = !status.hasUsers;
  const isPending = login.isPending || setup.isPending;
  const errorMessage = setup.error?.message ?? login.error?.message;

  function onSubmit(event: FormEvent) {
    event.preventDefault();
    if (isFirstRun) {
      setup.mutate({
        email: email.trim(),
        password,
        name: name.trim() || undefined,
      });
    } else {
      login.mutate({ email: email.trim(), password });
    }
  }

  return (
    <main className="flex min-h-dvh items-center justify-center bg-background px-4 py-12">
      <div className="w-full max-w-sm rounded-xl border bg-card p-6 shadow-sm">
        <div className="mb-6 flex flex-col gap-2">
          <div className="flex items-center gap-2 font-semibold tracking-tight">
            <KvistMark className="size-5" />
            Kvist
          </div>
          <h1 className="text-lg font-semibold tracking-tight">
            {isFirstRun ? "Create administrator account" : "Sign in"}
          </h1>
          <p className="text-xs text-muted-foreground">
            {isFirstRun
              ? "Set up the initial admin account to lock down this Kvist control plane."
              : "Authenticate to access branches, SQL editor, backups, and settings."}
          </p>
        </div>

        <form onSubmit={onSubmit} className="flex flex-col gap-4">
          {isFirstRun ? (
            <div className="flex flex-col gap-1.5">
              <Label htmlFor="admin-name">Name</Label>
              <Input
                id="admin-name"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="Admin"
                autoComplete="name"
              />
            </div>
          ) : null}

          <div className="flex flex-col gap-1.5">
            <Label htmlFor="auth-email">Email</Label>
            <Input
              id="auth-email"
              type="email"
              value={email}
              onChange={(e) => setEmail(e.target.value)}
              placeholder="admin@example.com"
              autoComplete="email"
              autoFocus
              required
            />
          </div>

          <div className="flex flex-col gap-1.5">
            <Label htmlFor="auth-password">Password</Label>
            <Input
              id="auth-password"
              type="password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              placeholder={isFirstRun ? "At least 8 characters" : "••••••••"}
              minLength={8}
              autoComplete={isFirstRun ? "new-password" : "current-password"}
              required
            />
          </div>

          <FormError message={errorMessage} />

          <Button type="submit" disabled={isPending} className="w-full">
            {isFirstRun ? <ShieldCheckIcon className="size-4" /> : <LockIcon className="size-4" />}
            {isPending
              ? isFirstRun
                ? "Creating account…"
                : "Signing in…"
              : isFirstRun
                ? "Create admin & sign in"
                : "Sign in"}
          </Button>
        </form>
      </div>
    </main>
  );
}
