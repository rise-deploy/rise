import React, { useCallback, useEffect, useState } from 'react';
import { errorText, isApiError } from '../lib/api-error';
import { REAUTH_FAILED, signInAgain } from '../lib/auth';
import { Alert, Field, Input, KV, KVRow, PanelBody, PanelHead } from '../components/r-ui';
import {
    confirmAction,
    ConnectorAction,
    ConnectorConfirmation,
    Unattended,
    denyAction,
    getConfirmation,
} from '../lib/connector-api';
import { ApprovalButtons, ApprovalLoading, ApprovalNotice, ApprovalPage } from './approval-page';
import { describeAccess } from './device-access-editor';
import { CLI_LOGIN_CEILINGS } from './connect';

type Phase =
    | { kind: 'loading' }
    | { kind: 'confirm'; confirmation: ConnectorConfirmation }
    | { kind: 'done'; message: string; tone: 'info' | 'err' }
    | { kind: 'error'; message: string };

const REAUTH_RETRY = `${REAUTH_FAILED} Then reopen the link.`;

function title(action: ConnectorAction): string {
    switch (action.kind) {
        case 'delete_project': return `Delete ${action.project}?`;
        case 'delete_environment': return `Delete ${action.environment} from ${action.project}?`;
        case 'secret_input': return `Enter ${action.key}`;
        case 'cli_login': return 'Sign in the Rise CLI?';
        case 'create_service_account': return `Let CI deploy ${action.project}?`;
        case 'update_service_account': return `Update ${action.service_account}?`;
        case 'request_access': return 'Give this app more access?';
    }
}

/** A CLI sign-in limit as the consent page describes it, e.g. `Develop — deploy and change variables`. */
function cliLimitLabel(limit: string): string {
    return CLI_LOGIN_CEILINGS.find((c) => c.value === limit)?.label ?? limit;
}

/** Just its name, e.g. `Develop`. */
function cliLimitName(limit: string): string {
    return cliLimitLabel(limit).split(' — ')[0];
}

const UNATTENDED_LABELS: Record<Unattended, string> = {
    'cli-login': 'CLI sign-ins',
    delete: 'deletes',
};

/** What an app may do without asking, e.g. `CLI sign-ins, deletes`. */
export function describeUnattended(unattended: Unattended[]): string {
    return unattended.map((u) => UNATTENDED_LABELS[u] ?? u).join(', ');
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
                            ? 'Confirmed. Working on it…'
                            : `This was already ${confirmation.status}.`),
                });
                return;
            }
            if (confirmation.reauth_required) {
                if (!signInAgain()) setPhase({ kind: 'error', message: REAUTH_RETRY });
                return;
            }
            setPhase({ kind: 'confirm', confirmation });
        } catch (err) {
            setPhase({ kind: 'error', message: errorText(err) });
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
                setPhase({ kind: 'done', tone: 'info', message: `${result.outcome ?? 'Done'}. You can go back to the app.` });
            } else {
                await denyAction(confirmation.id);
                setPhase({ kind: 'done', tone: 'info', message: 'Denied.' });
            }
        } catch (err) {
            if (approve && isApiError(err, 401) && signInAgain()) return;
            setPhase({ kind: 'error', message: isApiError(err, 401) ? REAUTH_RETRY : errorText(err) });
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
        <ApprovalPage title="Confirm an action" sub="An app needs your OK.">
            {phase.kind === 'loading' && <ApprovalLoading />}

            {phase.kind === 'confirm' && (() => {
                const { confirmation } = phase;
                const action = confirmation.action;
                const current = confirmation.current_access;
                const problem = blocker(confirmation);
                const destructive = action.kind === 'delete_project' || action.kind === 'delete_environment';
                return (
                    <>
                        <PanelHead title={title(action)} sub={`Asked by ${confirmation.client.name} (${confirmation.client.host})`} />
                        <PanelBody>
                            <div className="r-approval" style={{ gap: 14 }}>
                                {action.kind === 'delete_project' && (
                                    <>
                                        <Alert tone="warn" icon="info">
                                            This stops all deployments and deletes its environments, variables, domains and
                                            service accounts. This can't be undone.
                                        </Alert>
                                        <Field label={`Type ${action.project} to confirm`}>
                                            <Input value={typedName} onChange={(e) => setTypedName(e.target.value)} className="mono" />
                                        </Field>
                                    </>
                                )}
                                {action.kind === 'delete_environment' && (
                                    <Alert tone="warn" icon="info">
                                        This stops its deployments and deletes its variables and domains.
                                    </Alert>
                                )}
                                {action.kind === 'secret_input' && (
                                    <>
                                        <KV>
                                            <KVRow k="Project">{action.project}</KVRow>
                                            <KVRow k="Variable"><span className="mono">{action.key}</span></KVRow>
                                            <KVRow k="Environment">{action.environment ?? 'All'}</KVRow>
                                        </KV>
                                        <Field label="Value" hint="Encrypted. The app can't see it.">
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
                                        <div className="r-code-box">
                                            <div className="label">Code in your terminal</div>
                                            <div className="code mono">{action.user_code}</div>
                                        </div>
                                        <KV>
                                            {confirmation.cli_login?.client_name && <KVRow k="Device">{confirmation.cli_login.client_name}</KVRow>}
                                            {confirmation.cli_login?.client_ip && <KVRow k="IP address">{confirmation.cli_login.client_ip}</KVRow>}
                                            {confirmation.cli_login?.access && (
                                                <KVRow k={problem ? 'Asks for' : 'Access'}>
                                                    {confirmation.cli_login.access.kind === 'full'
                                                        ? 'Full access'
                                                        : describeAccess(confirmation.cli_login.access)}
                                                </KVRow>
                                            )}
                                        </KV>
                                        {problem ? (
                                            <Alert tone="err" icon="info">
                                                <strong>Can't approve this sign-in.</strong> {problem}.
                                            </Alert>
                                        ) : (
                                            <Alert tone="warn" icon="info">
                                                Only confirm if this matches the code in your terminal. The CLI can deploy.
                                            </Alert>
                                        )}
                                    </>
                                )}
                                {action.kind === 'request_access' && (
                                    <>
                                        <div className="r-quote">
                                            <div className="label">Reason given</div>
                                            {action.reason}
                                        </div>
                                        <KV>
                                            {action.grants && action.grants.length > 0 && (
                                                <KVRow k="Asks for">
                                                    {describeAccess({ kind: 'restricted', grants: action.grants })}
                                                </KVRow>
                                            )}
                                            {(action.cli_login || action.unattended?.includes('cli-login')) && (
                                                <KVRow k="CLI access">
                                                    {cliLimitName(action.cli_login ?? current?.cli_login ?? 'none')}
                                                    {action.cli_login && current && (
                                                        <span style={{ color: 'var(--text-soft)' }}>
                                                            {' '}(now {current.cli_login ? cliLimitName(current.cli_login) : 'none'})
                                                        </span>
                                                    )}
                                                </KVRow>
                                            )}
                                            {current && current.unattended_after.length > 0 && (
                                                <KVRow k="Without asking">{describeUnattended(current.unattended_after)}</KVRow>
                                            )}
                                            {confirmation.current_access && (
                                                <KVRow k="Has now">
                                                    {describeAccess(confirmation.current_access.access)}
                                                </KVRow>
                                            )}
                                        </KV>
                                        <Alert tone="warn" icon="info">
                                            Only confirm if you asked it to do something that needs this.
                                            {current?.unattended_after.includes('cli-login') &&
                                                ' It can deploy on its own, but a malicious prompt could sign in someone else.'}
                                            {current?.unattended_after.includes('delete') &&
                                                " It can delete projects it manages without asking. Deletes can't be undone."}
                                            {current?.unattended.includes('cli-login') &&
                                                !current.unattended_after.includes('cli-login') &&
                                                ' It will ask you before each CLI sign-in again.'}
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
                                            Anyone with a token from this issuer and these claims can deploy to this project
                                            and read its secrets. Only confirm if you recognize them.
                                        </Alert>
                                    </>
                                )}
                                <div className="r-approval-foot">
                                    <ApprovalButtons
                                        approveLabel={destructive ? 'Delete' : 'Confirm'}
                                        danger={destructive}
                                        busy={busy}
                                        disabled={problem !== null}
                                        onApprove={() => decide(confirmation, true)}
                                        onDeny={() => decide(confirmation, false)}
                                    />
                                </div>
                            </div>
                        </PanelBody>
                    </>
                );
            })()}

            {phase.kind === 'done' && (
                <ApprovalNotice tone={phase.tone} icon={phase.tone === 'err' ? 'info' : 'check'}>
                    {phase.message}
                </ApprovalNotice>
            )}

            {phase.kind === 'error' && <ApprovalNotice>{phase.message}</ApprovalNotice>}
        </ApprovalPage>
    );
}
