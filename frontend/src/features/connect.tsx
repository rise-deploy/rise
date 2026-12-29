import React, { useCallback, useEffect, useState } from 'react';
import { CONFIG } from '../lib/config';
import { useQueryParam } from '../lib/navigation';
import { Alert, Button, Field, KV, KVRow, Panel, PanelBody, PanelHead, Select } from '../components/r-ui';
import { approveConnection, ConnectionRequest, denyConnection, getConnectionRequest } from '../lib/connector-api';
import { AccessEditor, GrantRow, Preset, requestFromRows, rowsFromRequest, rowsProblem } from './device-access-editor';

type Phase =
    | { kind: 'loading' }
    | { kind: 'confirm'; request: ConnectionRequest }
    | { kind: 'redirecting'; approved: boolean }
    | { kind: 'error'; message: string };

/** Marks the return from the sign-in this page started, so it never loops. */
const REAUTH_MARKER = 'reauth';

const REAUTH_FAILED = 'Rise could not confirm a recent sign-in. Sign out, sign in again, and connect the app once more.';

/** What a connector may do on projects it creates. Never a preset that deploys. */
const CREATED_PROJECT_PRESETS: { value: Preset; label: string }[] = [
    { value: 'manage', label: 'Manage (configure, variables, service accounts, stop & roll back)' },
    { value: 'read', label: 'Read' },
];

const CLI_LOGIN_CEILINGS: { value: string; label: string }[] = [
    { value: 'develop', label: 'Develop (deploy, logs, variables)' },
    { value: 'deploy', label: 'Deploy' },
    { value: 'read', label: 'Read' },
    { value: 'manage', label: 'Manage' },
    { value: 'admin', label: 'Admin' },
    { value: 'full', label: 'Full access' },
];

function errorMessage(err: unknown): string {
    const message = err instanceof Error ? err.message : String(err);
    const json = message.indexOf('{');
    if (json >= 0) {
        try {
            const body = JSON.parse(message.slice(json));
            if (typeof body.error === 'string') return body.error;
        } catch {
            // Not JSON: fall through to the raw message.
        }
    }
    return message;
}

function isAuthError(err: unknown): boolean {
    return err instanceof Error && err.message === 'Authentication required';
}

/** Approving needs a fresh sign-in: go through the login and back, once. */
function signInAgain(): boolean {
    const url = new URL(window.location.href);
    if (url.searchParams.has(REAUTH_MARKER)) return false;
    url.searchParams.set(REAUTH_MARKER, '1');
    window.location.href = `${CONFIG.backendUrl}/api/v1/auth/signin/start?rd=${encodeURIComponent(url.toString())}`;
    return true;
}

/** A connector never deploys or reads values: drop what it asked for of those. */
function connectorRows(rows: GrantRow[]): GrantRow[] {
    return rows.map((row) => ({
        ...row,
        permissions: row.permissions.filter((p) => p !== 'deploy' && p !== 'secrets'),
    }));
}

/** What each `?error=` code from `/oauth/authorize` means. Unknown codes get
 * a generic message: the page never shows text taken from the URL. */
const AUTHORIZE_ERRORS: Record<string, string> = {
    missing_client: 'The app did not say which client it is.',
    client_lookup_failed: 'Rise could not look up this app. Try again.',
    unknown_client: 'Rise does not know this app. Try connecting it again from the app.',
    client_document: "Rise could not read this app's metadata document.",
    client_not_allowed: 'This app is not allowed to connect to Rise.',
    unregistered_redirect: "The app's redirect address is not registered for it.",
    missing_redirect: 'The app did not say where to return after you approve.',
};

function authorizeErrorMessage(code: string): string {
    return AUTHORIZE_ERRORS[code] ?? 'The app sent a request Rise could not use.';
}

/**
 * The consent page of the MCP connector's OAuth flow (ADR-0007 §3):
 * `/oauth/authorize` sends the browser here with `?request=<id>`, or with
 * `?error=` when the request could not even be trusted with a redirect.
 */
export function Connect() {
    const [requestId] = useQueryParam('request');
    const [authorizeError] = useQueryParam('error');
    const [phase, setPhase] = useState<Phase>(
        authorizeError
            ? { kind: 'error', message: authorizeErrorMessage(authorizeError) }
            : requestId
              ? { kind: 'loading' }
              : { kind: 'error', message: 'This page is opened by an app connecting to Rise.' },
    );
    const [busy, setBusy] = useState(false);
    const [full, setFull] = useState(false);
    const [rows, setRows] = useState<GrantRow[]>([]);
    const [createProjects, setCreateProjects] = useState(true);
    const [createdPreset, setCreatedPreset] = useState<Preset>('manage');
    const [cliLogin, setCliLogin] = useState(false);
    const [cliCeiling, setCliCeiling] = useState('develop');

    const lookup = useCallback(async (id: string) => {
        try {
            const request = await getConnectionRequest(id);
            if (request.reauth_required) {
                if (!signInAgain()) setPhase({ kind: 'error', message: REAUTH_FAILED });
                return;
            }
            setFull(request.requested_access.kind === 'full');
            setRows(connectorRows(rowsFromRequest(request.requested_access)));
            setPhase({ kind: 'confirm', request });
        } catch (err) {
            setPhase({ kind: 'error', message: errorMessage(err) });
        }
    }, []);

    useEffect(() => {
        if (requestId && !authorizeError) lookup(requestId);
    }, [requestId, authorizeError, lookup]);

    const problem = (() => {
        const rowProblem = rowsProblem(full, rows, true);
        if (rowProblem) return rowProblem;
        if (!full && rows.length === 0 && !createProjects) {
            return 'Grant access to at least one project, or let the app create projects.';
        }
        return null;
    })();

    const decide = async (request: ConnectionRequest, approve: boolean) => {
        setBusy(true);
        try {
            const redirect = approve
                ? await approveConnection(request.id, {
                      access: requestFromRows(full, rows),
                      ...(createProjects ? { create_projects: createdPreset } : {}),
                      ...(cliLogin ? { cli_login: cliCeiling } : {}),
                  })
                : await denyConnection(request.id);
            setPhase({ kind: 'redirecting', approved: approve });
            window.location.href = redirect;
        } catch (err) {
            if (approve && isAuthError(err) && signInAgain()) return;
            setPhase({ kind: 'error', message: isAuthError(err) ? REAUTH_FAILED : errorMessage(err) });
        } finally {
            setBusy(false);
        }
    };

    return (
        <section style={{ maxWidth: 640, margin: '0 auto' }}>
            <div className="r-page-head">
                <div className="title-stack">
                    <h1 className="r-page-title">Connect an app</h1>
                    <div className="r-page-sub">An AI agent or app asks to work with Rise on your behalf.</div>
                </div>
            </div>

            <Panel>
                {phase.kind === 'loading' && (
                    <PanelBody>
                        <div style={{ display: 'flex', justifyContent: 'center', padding: 24 }}>
                            <span className="r-spinner lg" />
                        </div>
                    </PanelBody>
                )}

                {phase.kind === 'confirm' && (
                    <>
                        <PanelHead
                            title={`Allow ${phase.request.client.name} to use Rise?`}
                            sub="It acts as you, within what you allow here. It can't deploy new code or read secret values."
                        />
                        <PanelBody>
                            <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
                                <KV>
                                    <KVRow k="App">{phase.request.client.name}</KVRow>
                                    <KVRow k={phase.request.client.verified ? 'Published by' : 'Returns to'}>
                                        <span className="mono">{phase.request.client.host}</span>
                                    </KVRow>
                                    <KVRow k="Expires">
                                        After {phase.request.grant_idle_expiry_days} days unused, at most{' '}
                                        {phase.request.grant_absolute_expiry_days} days
                                    </KVRow>
                                </KV>
                                {!phase.request.client.verified && (
                                    <Alert tone="warn" icon="info">
                                        Rise can't verify who publishes this app: its name is its own claim. Only continue
                                        if you just connected it yourself and expect to return to{' '}
                                        <span className="mono">{phase.request.client.host}</span>.
                                    </Alert>
                                )}

                                <Field label="Existing projects">
                                    <AccessEditor
                                        requested={phase.request.requested_access}
                                        full={full}
                                        rows={rows}
                                        connector
                                        onChange={(nextFull, nextRows) => {
                                            setFull(nextFull);
                                            setRows(nextRows);
                                        }}
                                    />
                                </Field>

                                <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                                    <label style={{ display: 'flex', gap: 6, alignItems: 'center' }}>
                                        <input
                                            type="checkbox"
                                            checked={createProjects}
                                            onChange={(e) => setCreateProjects(e.target.checked)}
                                        />
                                        Create projects, with this access to the projects it creates:
                                    </label>
                                    {createProjects && (
                                        <Select
                                            value={createdPreset}
                                            onChange={(value) => setCreatedPreset(value as Preset)}
                                            options={CREATED_PROJECT_PRESETS}
                                        />
                                    )}
                                </div>

                                <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                                    <label style={{ display: 'flex', gap: 6, alignItems: 'center' }}>
                                        <input type="checkbox" checked={cliLogin} onChange={(e) => setCliLogin(e.target.checked)} />
                                        Ask to sign in a Rise CLI for you, at most with:
                                    </label>
                                    {cliLogin && (
                                        <>
                                            <Select value={cliCeiling} onChange={setCliCeiling} options={CLI_LOGIN_CEILINGS} />
                                            <div style={{ fontSize: 12.5, color: 'var(--text-muted)' }}>
                                                Each CLI login still needs your confirmation in the browser. A CLI can deploy.
                                            </div>
                                        </>
                                    )}
                                </div>

                                {problem && <Alert tone="err" icon="info">{problem}</Alert>}
                                <div style={{ display: 'flex', gap: 8 }}>
                                    <Button
                                        variant="primary"
                                        icon="check"
                                        loading={busy}
                                        disabled={problem !== null}
                                        onClick={() => decide(phase.request, true)}
                                    >
                                        Allow
                                    </Button>
                                    <Button icon="close" disabled={busy} onClick={() => decide(phase.request, false)}>
                                        Deny
                                    </Button>
                                </div>
                                <div style={{ fontSize: 12.5, color: 'var(--text-muted)' }}>
                                    You can disconnect it any time from your profile.
                                </div>
                            </div>
                        </PanelBody>
                    </>
                )}

                {phase.kind === 'redirecting' && (
                    <PanelBody>
                        <Alert tone="info" icon={phase.approved ? 'check' : 'close'}>
                            {phase.approved ? 'Connected. Returning to the app…' : 'Denied. Returning to the app…'}
                        </Alert>
                    </PanelBody>
                )}

                {phase.kind === 'error' && (
                    <PanelBody>
                        <Alert tone="err" icon="info">{phase.message}</Alert>
                    </PanelBody>
                )}
            </Panel>
        </section>
    );
}
