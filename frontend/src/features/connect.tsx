import React, { useCallback, useEffect, useState } from 'react';
import { errorText, isApiError } from '../lib/api-error';
import { REAUTH_FAILED, signInAgain } from '../lib/auth';
import { useQueryParam } from '../lib/navigation';
import { Alert, Avatar, colorFor, PanelBody, Select, Toggle } from '../components/r-ui';
import { Icon } from '../components/icon';
import { approveConnection, ConnectionRequest, denyConnection, getConnectionRequest } from '../lib/connector-api';
import { ApprovalButtons, ApprovalLoading, ApprovalNotice, ApprovalPage } from './approval-page';
import { AccessEditor, CONNECTOR_EXCLUDED, GrantRow, Preset, requestFromRows, rowsFromRequest, rowsProblem } from './device-access-editor';

type Phase =
    | { kind: 'loading' }
    | { kind: 'confirm'; request: ConnectionRequest }
    | { kind: 'redirecting'; approved: boolean }
    | { kind: 'error'; message: string };

const REAUTH_RETRY = `${REAUTH_FAILED} Then connect the app once more.`;

/** What a connector may do on projects it creates. Never a preset that deploys. */
const CREATED_PROJECT_PRESETS: { value: Preset; label: string }[] = [
    { value: 'manage', label: 'Manage — configure, variables, service accounts, stop & roll back' },
    { value: 'read', label: 'Read — view only' },
];

/** What a CLI it signs in may hold at most, from least to most. */
export const CLI_LOGIN_CEILINGS: { value: string; label: string }[] = [
    { value: 'read', label: 'Read — view only' },
    { value: 'deploy', label: 'Deploy — deploy, logs, stop & roll back' },
    { value: 'develop', label: 'Develop — deploy and change variables' },
    { value: 'manage', label: "Manage — configure, variables, service accounts (can't deploy)" },
    { value: 'admin', label: 'Admin — everything on a project, deploying included' },
    { value: 'full', label: 'Full access — everything you can do in Rise' },
];

/** A connector never deploys or reads values: drop what it asked for of those. */
function connectorRows(rows: GrantRow[]): GrantRow[] {
    return rows.map((row) => ({
        ...row,
        permissions: row.permissions.filter((p) => !CONNECTOR_EXCLUDED.includes(p)),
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
                if (!signInAgain()) setPhase({ kind: 'error', message: REAUTH_RETRY });
                return;
            }
            setFull(request.requested_access.kind === 'full');
            setRows(connectorRows(rowsFromRequest(request.requested_access)));
            setPhase({ kind: 'confirm', request });
        } catch (err) {
            setPhase({ kind: 'error', message: errorText(err) });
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
            if (approve && isApiError(err, 401) && signInAgain()) return;
            setPhase({ kind: 'error', message: isApiError(err, 401) ? REAUTH_RETRY : errorText(err) });
        } finally {
            setBusy(false);
        }
    };

    return (
        <ApprovalPage
            title="Connect an app"
            sub="An AI agent or app asks to work with Rise on your behalf."
            maxWidth={640}
        >
            {phase.kind === 'loading' && <ApprovalLoading />}

            {phase.kind === 'confirm' && (() => {
                const { client } = phase.request;
                return (
                    <PanelBody>
                        <div className="r-approval">
                            <div className="r-approval-app">
                                <Avatar label={client.name} color={colorFor(client.host)} size={40} />
                                <div style={{ minWidth: 0 }}>
                                    <div className="name">{client.name} wants to use Rise as you</div>
                                    <div className={client.verified ? 'host verified' : 'host'}>
                                        {client.verified && <Icon name="check" size={12} />}
                                        <span className="mono">{client.host}</span>
                                        {client.verified ? ' · verified publisher' : ' · unverified'}
                                    </div>
                                </div>
                            </div>
                            {client.verified ? (
                                <Alert tone="info" icon="lock">
                                    It can only do what you allow below, and never deploys new code or reads secret values
                                    itself.
                                </Alert>
                            ) : (
                                <Alert tone="warn" icon="info">
                                    Rise can't verify who publishes this app: its name is its own claim. Only continue if
                                    you just connected it yourself and expect to return to{' '}
                                    <span className="mono">{client.host}</span>.
                                </Alert>
                            )}

                            <div className="r-approval-section">
                                <h2 className="r-section-label">Existing projects</h2>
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
                            </div>

                            <div className="r-approval-section">
                                <h2 className="r-section-label">Also allow</h2>
                                <div className="r-toggles">
                                    <Toggle
                                        on={createProjects}
                                        onChange={setCreateProjects}
                                        title="Create projects"
                                        text="New projects are yours. It gets this access to the ones it creates:"
                                    >
                                        <Select
                                            value={createdPreset}
                                            onChange={(value) => setCreatedPreset(value as Preset)}
                                            options={CREATED_PROJECT_PRESETS}
                                        />
                                    </Toggle>
                                    <Toggle
                                        on={cliLogin}
                                        onChange={setCliLogin}
                                        title="Sign in the Rise CLI for you"
                                        text="How it deploys: the CLI builds and pushes your code. Each sign-in asks you here first."
                                    >
                                        <Select value={cliCeiling} onChange={setCliCeiling} options={CLI_LOGIN_CEILINGS} />
                                        <div className="note">
                                            The most a CLI it signs in may hold, on the projects it can reach.
                                        </div>
                                    </Toggle>
                                </div>
                            </div>

                            <div className="r-approval-foot">
                                {problem && <Alert tone="err" icon="info">{problem}</Alert>}
                                <ApprovalButtons
                                    approveLabel="Allow"
                                    busy={busy}
                                    disabled={problem !== null}
                                    onApprove={() => decide(phase.request, true)}
                                    onDeny={() => decide(phase.request, false)}
                                />
                                <div className="note">
                                    Expires after {phase.request.grant_idle_expiry_days} days unused, and after{' '}
                                    {phase.request.grant_absolute_expiry_days} days at most. Disconnect it any time from
                                    your profile.
                                </div>
                            </div>
                        </div>
                    </PanelBody>
                );
            })()}

            {phase.kind === 'redirecting' && (
                <ApprovalNotice tone="info" icon={phase.approved ? 'check' : 'close'}>
                    {phase.approved ? 'Connected. Returning to the app…' : 'Denied. Returning to the app…'}
                </ApprovalNotice>
            )}

            {phase.kind === 'error' && <ApprovalNotice>{phase.message}</ApprovalNotice>}
        </ApprovalPage>
    );
}
