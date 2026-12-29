import React, { useCallback, useEffect, useState } from 'react';
import { CONFIG } from '../lib/config';
import { Alert, Button, Field, Input, KV, KVRow, Panel, PanelBody, PanelHead } from '../components/r-ui';
import {
    confirmAction,
    ConnectorAction,
    ConnectorConfirmation,
    denyAction,
    getConfirmation,
} from '../lib/connector-api';
import type { AccessRequest } from './device-access-editor';

type Phase =
    | { kind: 'loading' }
    | { kind: 'confirm'; confirmation: ConnectorConfirmation }
    | { kind: 'done'; message: string; tone: 'info' | 'err' }
    | { kind: 'error'; message: string };

const REAUTH_MARKER = 'reauth';
const REAUTH_FAILED = 'Rise could not confirm a recent sign-in. Sign out, sign in again, and reopen the link.';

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

function signInAgain(): boolean {
    const url = new URL(window.location.href);
    if (url.searchParams.has(REAUTH_MARKER)) return false;
    url.searchParams.set(REAUTH_MARKER, '1');
    window.location.href = `${CONFIG.backendUrl}/api/v1/auth/signin/start?rd=${encodeURIComponent(url.toString())}`;
    return true;
}

function title(action: ConnectorAction): string {
    switch (action.kind) {
        case 'delete_project': return `Delete project ${action.project}?`;
        case 'delete_environment': return `Delete environment ${action.environment} of ${action.project}?`;
        case 'secret_input': return `Set the secret ${action.key}`;
        case 'cli_login': return 'Sign in a Rise CLI?';
        case 'create_service_account': return `Let a CI system deploy ${action.project}?`;
        case 'update_service_account': return `Change service account ${action.service_account}?`;
    }
}

function describeAccess(access: AccessRequest): string {
    if (access.kind === 'full') return 'Full access: everything you can do in Rise';
    return access.grants
        .map((g) => `${g.environment ? `${g.project}/${g.environment}` : g.project}: ${g.preset ?? g.permissions?.join(', ') ?? ''}`)
        .join(' · ');
}

/** Confirm or deny an action a connected app asked for (ADR-0007 §7–§9). */
export function ConfirmConnectorAction({ confirmationId }: { confirmationId: string }) {
    const [phase, setPhase] = useState<Phase>({ kind: 'loading' });
    const [busy, setBusy] = useState(false);
    const [value, setValue] = useState('');
    const [typedName, setTypedName] = useState('');

    const load = useCallback(async () => {
        try {
            const confirmation = await getConfirmation(confirmationId);
            if (confirmation.status !== 'pending') {
                setPhase({
                    kind: 'done',
                    tone: confirmation.status === 'failed' ? 'err' : 'info',
                    message:
                        confirmation.outcome ??
                        (confirmation.status === 'executing'
                            ? 'You confirmed this; Rise is carrying it out.'
                            : `This action was already ${confirmation.status}.`),
                });
                return;
            }
            if (confirmation.reauth_required) {
                if (!signInAgain()) setPhase({ kind: 'error', message: REAUTH_FAILED });
                return;
            }
            setPhase({ kind: 'confirm', confirmation });
        } catch (err) {
            setPhase({ kind: 'error', message: errorMessage(err) });
        }
    }, [confirmationId]);

    useEffect(() => {
        load();
    }, [load]);

    const decide = async (confirmation: ConnectorConfirmation, approve: boolean) => {
        setBusy(true);
        try {
            if (approve) {
                const result = await confirmAction(
                    confirmation.id,
                    confirmation.action.kind === 'secret_input' ? value : undefined,
                );
                setPhase({ kind: 'done', tone: 'info', message: `${result.outcome ?? 'Done'}. You can return to your agent.` });
            } else {
                await denyAction(confirmation.id);
                setPhase({ kind: 'done', tone: 'info', message: 'Denied. The app was told so.' });
            }
        } catch (err) {
            if (approve && isAuthError(err) && signInAgain()) return;
            setPhase({ kind: 'error', message: isAuthError(err) ? REAUTH_FAILED : errorMessage(err) });
        } finally {
            setBusy(false);
            setValue('');
        }
    };

    const blocker = (confirmation: ConnectorConfirmation): string | null => {
        const action = confirmation.action;
        if (action.kind === 'secret_input' && !value) return 'Enter the value';
        if (action.kind === 'delete_project' && typedName !== action.project) return 'Type the project name';
        if (action.kind === 'cli_login' && confirmation.cli_login?.problem) return confirmation.cli_login.problem;
        return null;
    };

    return (
        <section style={{ maxWidth: 560, margin: '0 auto' }}>
            <div className="r-page-head">
                <div className="title-stack">
                    <h1 className="r-page-title">Confirm an action</h1>
                    <div className="r-page-sub">A connected app asks you to confirm something it can't do alone.</div>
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

                {phase.kind === 'confirm' && (() => {
                    const { confirmation } = phase;
                    const action = confirmation.action;
                    const problem = blocker(confirmation);
                    const destructive = action.kind === 'delete_project' || action.kind === 'delete_environment';
                    return (
                        <>
                            <PanelHead title={title(action)} sub={`Asked by ${confirmation.client.name} (${confirmation.client.host})`} />
                            <PanelBody>
                                <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
                                    {action.kind === 'delete_project' && (
                                        <>
                                            <Alert tone="warn" icon="info">
                                                This stops every deployment of <strong>{action.project}</strong> and deletes
                                                its environments, variables, domains and service accounts. It can't be undone.
                                            </Alert>
                                            <Field label={`Type ${action.project} to confirm`}>
                                                <Input value={typedName} onChange={(e) => setTypedName(e.target.value)} className="mono" />
                                            </Field>
                                        </>
                                    )}
                                    {action.kind === 'delete_environment' && (
                                        <Alert tone="warn" icon="info">
                                            This stops the deployments in <strong>{action.environment}</strong> and deletes its
                                            variables and domains.
                                        </Alert>
                                    )}
                                    {action.kind === 'secret_input' && (
                                        <>
                                            <KV>
                                                <KVRow k="Project">{action.project}</KVRow>
                                                <KVRow k="Variable"><span className="mono">{action.key}</span></KVRow>
                                                <KVRow k="Environment">{action.environment ?? 'all (project-wide)'}</KVRow>
                                            </KV>
                                            <Field label="Value" hint="Stored encrypted. The app that asked never sees it.">
                                                <Input
                                                    type="password"
                                                    autoComplete="off"
                                                    value={value}
                                                    onChange={(e) => setValue(e.target.value)}
                                                    className="mono"
                                                />
                                            </Field>
                                        </>
                                    )}
                                    {action.kind === 'cli_login' && (
                                        <>
                                            <div className="mono" style={{ fontSize: 24, fontWeight: 600, letterSpacing: '0.12em', textAlign: 'center' }}>
                                                {action.user_code}
                                            </div>
                                            <KV>
                                                {confirmation.cli_login?.client_name && <KVRow k="Device">{confirmation.cli_login.client_name}</KVRow>}
                                                {confirmation.cli_login?.client_ip && <KVRow k="IP address">{confirmation.cli_login.client_ip}</KVRow>}
                                                {confirmation.cli_login?.access && (
                                                    <KVRow k="Access">{describeAccess(confirmation.cli_login.access)}</KVRow>
                                                )}
                                            </KV>
                                            <Alert tone="warn" icon="info">
                                                Only confirm if this code matches the one in the terminal you or your agent just
                                                started. The CLI can deploy with the access above.
                                            </Alert>
                                        </>
                                    )}
                                    {(action.kind === 'create_service_account' || action.kind === 'update_service_account') && (
                                        <>
                                            <KV>
                                                <KVRow k="Project">{action.project}</KVRow>
                                                {action.kind === 'update_service_account' && (
                                                    <KVRow k="Service account"><span className="mono">{action.service_account}</span></KVRow>
                                                )}
                                                {action.issuer_url !== undefined && (
                                                    <KVRow k="Token issuer"><span className="mono">{action.issuer_url}</span></KVRow>
                                                )}
                                                {action.claims !== undefined && (
                                                    <KVRow k="Required claims">
                                                        <span className="mono">
                                                            {Object.entries(action.claims).map(([k, v]) => `${k} = ${v}`).join(', ')}
                                                        </span>
                                                    </KVRow>
                                                )}
                                                {action.allowed_environments !== undefined && (
                                                    <KVRow k="Environments">
                                                        {action.allowed_environments.length > 0 ? action.allowed_environments.join(', ') : 'all'}
                                                    </KVRow>
                                                )}
                                            </KV>
                                            <Alert tone="warn" icon="info">
                                                Anyone who can get a token from this issuer with these claims can deploy
                                                code to the project, and that code can read its secrets. Only confirm if you
                                                recognize the issuer and the claims.
                                            </Alert>
                                        </>
                                    )}
                                    {problem && action.kind === 'cli_login' && <Alert tone="err" icon="info">{problem}</Alert>}
                                    <div style={{ display: 'flex', gap: 8 }}>
                                        <Button
                                            variant={destructive ? 'danger' : 'primary'}
                                            icon="check"
                                            loading={busy}
                                            disabled={problem !== null}
                                            onClick={() => decide(confirmation, true)}
                                        >
                                            {destructive ? 'Delete' : 'Confirm'}
                                        </Button>
                                        <Button icon="close" disabled={busy} onClick={() => decide(confirmation, false)}>
                                            Deny
                                        </Button>
                                    </div>
                                </div>
                            </PanelBody>
                        </>
                    );
                })()}

                {phase.kind === 'done' && (
                    <PanelBody>
                        <Alert tone={phase.tone} icon={phase.tone === 'err' ? 'info' : 'check'}>{phase.message}</Alert>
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
