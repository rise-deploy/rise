import React, { useCallback, useEffect, useState } from 'react';
import { errorText, isApiError } from '../lib/api-error';
import { REAUTH_FAILED, signInAgain } from '../lib/auth';
import { Alert, Field, Input, KV, KVRow, PanelBody, PanelHead } from '../components/r-ui';
import {
    confirmAction,
    ConnectorAction,
    ConnectorConfirmation,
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
        case 'delete_project': return `Delete project ${action.project}?`;
        case 'delete_environment': return `Delete environment ${action.environment} of ${action.project}?`;
        case 'secret_input': return `Set the secret ${action.key}`;
        case 'cli_login': return 'Sign in a Rise CLI?';
        case 'create_service_account': return `Let a CI system deploy ${action.project}?`;
        case 'update_service_account': return `Change service account ${action.service_account}?`;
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
                setPhase({ kind: 'done', tone: 'info', message: `${result.outcome ?? 'Done'}. You can return to your agent.` });
            } else {
                await denyAction(confirmation.id);
                setPhase({ kind: 'done', tone: 'info', message: 'Denied. The app was told so.' });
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
        <ApprovalPage title="Confirm an action" sub="A connected app asks you to confirm something it can't do alone.">
            {phase.kind === 'loading' && <ApprovalLoading />}

            {phase.kind === 'confirm' && (() => {
                const { confirmation } = phase;
                const action = confirmation.action;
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
                                        <div className="r-code-box">
                                            <div className="label">Code in the terminal</div>
                                            <div className="code mono">{action.user_code}</div>
                                        </div>
                                        <KV>
                                            {confirmation.cli_login?.client_name && <KVRow k="Device">{confirmation.cli_login.client_name}</KVRow>}
                                            {confirmation.cli_login?.client_ip && <KVRow k="IP address">{confirmation.cli_login.client_ip}</KVRow>}
                                            {confirmation.cli_login?.access && (
                                                <KVRow k={problem ? 'Asks for' : 'Access'}>
                                                    {confirmation.cli_login.access.kind === 'full'
                                                        ? 'Full access: everything you can do in Rise'
                                                        : describeAccess(confirmation.cli_login.access)}
                                                </KVRow>
                                            )}
                                        </KV>
                                        {problem ? (
                                            <Alert tone="err" icon="info">
                                                <strong>This sign-in can't be approved.</strong> {problem}.
                                            </Alert>
                                        ) : (
                                            <Alert tone="warn" icon="info">
                                                Only confirm if this code matches the one in the terminal you or your agent
                                                just started. The CLI can deploy with the access above.
                                            </Alert>
                                        )}
                                    </>
                                )}
                                {action.kind === 'request_access' && (
                                    <>
                                        <div className="r-quote">
                                            <div className="label">Its reason, in its own words</div>
                                            {action.reason}
                                        </div>
                                        <KV>
                                            {action.grants && action.grants.length > 0 && (
                                                <KVRow k="Projects">
                                                    {describeAccess({ kind: 'restricted', grants: action.grants })}
                                                </KVRow>
                                            )}
                                            {action.cli_login && (
                                                <KVRow k="CLI sign-ins">
                                                    Up to {cliLimitLabel(action.cli_login)}
                                                    {confirmation.current_access && (
                                                        <span style={{ color: 'var(--text-soft)' }}>
                                                            {' '}· now{' '}
                                                            {confirmation.current_access.cli_login
                                                                ? cliLimitName(confirmation.current_access.cli_login)
                                                                : 'none'}
                                                        </span>
                                                    )}
                                                </KVRow>
                                            )}
                                            {confirmation.current_access && (
                                                <KVRow k="It has now">
                                                    {describeAccess(confirmation.current_access.access)}
                                                </KVRow>
                                            )}
                                        </KV>
                                        <Alert tone="warn" icon="info">
                                            Only confirm if you asked it for something that needs this. It never gets to
                                            deploy or read secret values itself, but a CLI it signs in can deploy.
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
