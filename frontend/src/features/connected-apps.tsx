import React, { useCallback, useEffect, useState } from 'react';
import { Alert, Button, ConfirmDialog, Empty, Panel, PanelBody, PanelHead, Pill } from '../components/r-ui';
import { ApiError } from '../lib/api-error';
import { ConnectorGrant, listConnectorGrants, revokeConnectorGrant } from '../lib/connector-api';
import type { AccessRequest } from './device-access-editor';

function describeAccess(access: AccessRequest): string {
    if (access.kind === 'full') return 'Every project you can manage';
    if (access.grants.length === 0) return 'Only projects it creates';
    return access.grants
        .map((grant) => {
            const target = grant.environment ? `${grant.project}/${grant.environment}` : grant.project;
            const what = grant.preset ?? grant.permissions?.join(', ') ?? '';
            return what ? `${target} (${what})` : target;
        })
        .join(' · ');
}

function errorMessage(err: unknown): string {
    return err instanceof Error ? err.message : String(err);
}

/** Apps connected to Rise through the MCP connector, each revocable (ADR-0007 §5). */
export function ConnectedApps() {
    const [grants, setGrants] = useState<ConnectorGrant[] | null>(null);
    const [error, setError] = useState<string | null>(null);
    const [revoking, setRevoking] = useState<ConnectorGrant | null>(null);
    const [busy, setBusy] = useState(false);

    const load = useCallback(async () => {
        try {
            setGrants(await listConnectorGrants());
            setError(null);
        } catch (err) {
            // A Rise install without the connector has no such API: show nothing.
            if (err instanceof ApiError && err.status === 404) {
                setGrants([]);
                return;
            }
            setError(errorMessage(err));
        }
    }, []);

    useEffect(() => {
        load();
    }, [load]);

    const revoke = async () => {
        if (!revoking) return;
        setBusy(true);
        try {
            await revokeConnectorGrant(revoking.id);
            setRevoking(null);
            await load();
        } catch (err) {
            setError(errorMessage(err));
        } finally {
            setBusy(false);
        }
    };

    return (
        <Panel>
            <PanelHead title="Connected apps" sub="AI agents and apps you allowed to use Rise for you." />
            <PanelBody>
                {error && <Alert tone="err" icon="info">{error}</Alert>}
                {grants === null && !error && <span className="r-spinner" />}
                {grants !== null && grants.length === 0 && <Empty title="No connected apps" />}
                {grants !== null && grants.length > 0 && (
                    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
                        {grants.map((grant) => (
                            <div key={grant.id} style={{ display: 'flex', gap: 10, alignItems: 'flex-start' }}>
                                <div style={{ flex: 1, minWidth: 0 }}>
                                    <div style={{ display: 'flex', gap: 6, alignItems: 'center', flexWrap: 'wrap' }}>
                                        <strong>{grant.client.name}</strong>
                                        <span className="mono" style={{ fontSize: 12, color: 'var(--text-muted)' }}>
                                            {grant.client.host}
                                        </span>
                                        {!grant.client.verified && <Pill>unverified</Pill>}
                                    </div>
                                    <div style={{ fontSize: 12.5, color: 'var(--text-muted)', marginTop: 2 }}>
                                        {describeAccess(grant.access)}
                                        {grant.create_projects && ` · creates projects (${grant.create_projects})`}
                                        {grant.cli_login && ` · CLI logins (${grant.cli_login})`}
                                    </div>
                                    <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>
                                        Last used {new Date(grant.last_used_at).toLocaleString()} · expires{' '}
                                        {new Date(grant.expires_at).toLocaleDateString()}
                                    </div>
                                </div>
                                <Button size="sm" onClick={() => setRevoking(grant)}>
                                    Disconnect
                                </Button>
                            </div>
                        ))}
                    </div>
                )}
            </PanelBody>
            <ConfirmDialog
                isOpen={revoking !== null}
                onClose={() => setRevoking(null)}
                onConfirm={revoke}
                loading={busy}
                title={`Disconnect ${revoking?.client.name ?? ''}?`}
                message="The app loses access at once and has to be connected again."
                confirmText="Disconnect"
            />
        </Panel>
    );
}
