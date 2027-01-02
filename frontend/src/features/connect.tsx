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
    { value: 'manage', label: 'Manage — settings, variables, service accounts' },
    { value: 'read', label: 'Read — view only' },
];

/** What a CLI it signs in may hold at most, from least to most. */
export const CLI_LOGIN_CEILINGS: { value: string; label: string }[] = [
    { value: 'read', label: 'Read — view only' },
    { value: 'deploy', label: 'Deploy — deploy and view logs' },
    { value: 'develop', label: 'Develop — deploy and edit variables' },
    { value: 'manage', label: 'Manage — settings and variables, no deploys' },
    { value: 'admin', label: 'Admin — everything in a project' },
    { value: 'full', label: 'Full access — everything you can do' },
];

/** Limits a CLI may be signed in under without asking: none that can create
 * service accounts or delete projects. The server enforces it. */
const UNATTENDED_CLI_CEILINGS = ['read', 'deploy', 'develop'];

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
    missing_client: "This app didn't identify itself.",
    client_lookup_failed: "Couldn't look up this app. Try again.",
    unknown_client: 'Unknown app. Connect it again from the app.',
    client_document: "Couldn't verify this app.",
    client_not_allowed: "This app isn't allowed to connect.",
    unregistered_redirect: "This app's return address doesn't match.",
    missing_redirect: "This app didn't say where to return.",
};

function authorizeErrorMessage(code: string): string {
    return AUTHORIZE_ERRORS[code] ?? "This request isn't valid.";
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
              : { kind: 'error', message: "Open this page from the app you're connecting." },
    );
    const [busy, setBusy] = useState(false);
    const [full, setFull] = useState(false);
    const [rows, setRows] = useState<GrantRow[]>([]);
    const [createProjects, setCreateProjects] = useState(true);
    const [createdPreset, setCreatedPreset] = useState<Preset>('manage');
    const [cliLogin, setCliLogin] = useState(false);
    const [cliCeiling, setCliCeiling] = useState('develop');
    const [cliAlone, setCliAlone] = useState(false);
    const [deleteAlone, setDeleteAlone] = useState(false);
    const cliMayGoUnasked = UNATTENDED_CLI_CEILINGS.includes(cliCeiling);
    const cliUnattended = cliLogin && cliAlone && cliMayGoUnasked;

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
            return 'Choose a project, or allow creating projects.';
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
                      unattended: [
                          ...(cliUnattended ? (['cli-login'] as const) : []),
                          ...(deleteAlone ? (['delete'] as const) : []),
                      ],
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
            sub="An app wants to use your Rise account."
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
                                    <div className="name">{client.name} wants access to your account</div>
                                    <div className={client.verified ? 'host verified' : 'host'}>
                                        {client.verified && <Icon name="check" size={12} />}
                                        <span className="mono">{client.host}</span>
                                        {client.verified ? ' · verified' : ' · unverified'}
                                    </div>
                                </div>
                            </div>
                            {client.verified ? (
                                <Alert tone="info" icon="lock">
                                    {cliLogin
                                        ? "It can only deploy through the CLI sign-ins you allow."
                                        : "It can't deploy or see secret values."}
                                </Alert>
                            ) : (
                                <Alert tone="warn" icon="info">
                                    Rise can't verify this app. Only continue if you just connected it yourself.
                                </Alert>
                            )}

                            <div className="r-approval-section">
                                <h2 className="r-section-label">Projects</h2>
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
                                        text="With this access to the projects it creates"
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
                                        title="Sign in the Rise CLI"
                                        text="Needed to deploy"
                                    >
                                        <Select value={cliCeiling} onChange={setCliCeiling} options={CLI_LOGIN_CEILINGS} />
                                        <div className="note">
                                            The most a CLI can do.
                                        </div>
                                        {!cliMayGoUnasked ? (
                                            <div className="note">You approve each sign-in.</div>
                                        ) : (
                                            <label className="r-check">
                                                <input
                                                    type="checkbox"
                                                    checked={cliAlone}
                                                    onChange={(e) => setCliAlone(e.target.checked)}
                                                />
                                                <span>
                                                    Don't ask me each time
                                                    <span className="hint">
                                                        {cliAlone
                                                            ? 'A malicious prompt could sign in someone else.'
                                                            : 'You approve each sign-in.'}
                                                    </span>
                                                </span>
                                            </label>
                                        )}
                                    </Toggle>
                                    <Toggle
                                        on={deleteAlone}
                                        onChange={setDeleteAlone}
                                        title="Delete without asking"
                                        text="Projects and environments it manages. Can't be undone."
                                    />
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
                                    Access ends after {phase.request.grant_idle_expiry_days} days without use (
                                    {phase.request.grant_absolute_expiry_days} at most). Disconnect anytime in your profile.
                                </div>
                            </div>
                        </div>
                    </PanelBody>
                );
            })()}

            {phase.kind === 'redirecting' && (
                <ApprovalNotice tone="info" icon={phase.approved ? 'check' : 'close'}>
                    {phase.approved ? 'Connected. Taking you back…' : 'Denied. Taking you back…'}
                </ApprovalNotice>
            )}

            {phase.kind === 'error' && <ApprovalNotice>{phase.message}</ApprovalNotice>}
        </ApprovalPage>
    );
}
