import React from 'react';
import { Alert, Button, Panel, PanelBody } from '../components/r-ui';

/** The shell of a page where the user allows or denies a request: `/connect`, `/connect/confirm`, `/device`. */
export function ApprovalPage({
    title,
    sub,
    maxWidth = 560,
    children,
}: {
    title: string;
    sub: React.ReactNode;
    maxWidth?: number;
    children: React.ReactNode;
}) {
    return (
        <section style={{ maxWidth, margin: '0 auto' }}>
            <div className="r-page-head">
                <div className="title-stack">
                    <h1 className="r-page-title">{title}</h1>
                    <div className="r-page-sub">{sub}</div>
                </div>
            </div>
            <Panel>{children}</Panel>
        </section>
    );
}

export function ApprovalLoading() {
    return (
        <PanelBody>
            <div style={{ display: 'flex', justifyContent: 'center', padding: 24 }}>
                <span className="r-spinner lg" />
            </div>
        </PanelBody>
    );
}

/** A page's whole body as one alert: the outcome, or why it can't go on. */
export function ApprovalNotice({
    tone = 'err',
    icon = 'info',
    children,
}: {
    tone?: 'info' | 'err';
    icon?: string;
    children: React.ReactNode;
}) {
    return (
        <PanelBody>
            <Alert tone={tone} icon={icon}>{children}</Alert>
        </PanelBody>
    );
}

/** The approve/deny row. Deny stays available unless a decision is in flight. */
export function ApprovalButtons({
    approveLabel,
    danger = false,
    busy,
    disabled,
    onApprove,
    onDeny,
}: {
    approveLabel: string;
    danger?: boolean;
    busy: boolean;
    disabled: boolean;
    onApprove: () => void;
    onDeny: () => void;
}) {
    return (
        <div style={{ display: 'flex', gap: 8 }}>
            <Button variant={danger ? 'danger' : 'primary'} icon="check" loading={busy} disabled={disabled} onClick={onApprove}>
                {approveLabel}
            </Button>
            <Button icon="close" disabled={busy} onClick={onDeny}>
                Deny
            </Button>
        </div>
    );
}
