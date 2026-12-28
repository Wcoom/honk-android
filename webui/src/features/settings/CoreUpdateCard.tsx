import {useCallback, useEffect, useRef, useState} from 'react';
import {coreUpdateCapability} from '../../api/coreUpdate';
import {getApi} from '../../api/index';
import type {CoreUpdateStatus} from '../../api/model';
import {pause} from '../../api/wait';
import {LOCALE, useLang, useT} from '../../i18n';
import {formatBytes, localTime} from '../../i18n/format';
import {refetchAll, useCapabilities} from '../../store';
import {
  ActionHelp,
  Button,
  Card,
  ConfirmDialog,
  Disclosure,
  ErrorMessage,
  Kv,
  Light,
  Link,
  SkeletonBar,
  SkeletonGroup,
  toast,
  toastErrorDetail,
  type KvItem
} from '../../ui/ui';
import {settingsCard} from './nav';

const card = settingsCard('coreUpdate');
const RESTART_INITIAL_DELAY_MS = 1500;
const RESTART_POLL_INTERVAL_MS = 1500;
const RESTART_MAX_ATTEMPTS = 30;

const shortHash = (value: string | null) => (value ? value.slice(0, 12) : '');
const asError = (failure: unknown) => (failure instanceof Error ? failure : new Error(String(failure)));

export function CoreUpdateCard() {
  const t = useT();
  const lang = useLang();
  const locale = LOCALE[lang];
  const api = getApi();
  const caps = useCapabilities();
  const capability = coreUpdateCapability(caps.data);
  const available = capability?.available === true;

  const [status, setStatus] = useState<CoreUpdateStatus | null>(null);
  const [phase, setPhase] = useState<'idle' | 'checking' | 'applying'>('idle');
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [error, setError] = useState<Error | null>(null);
  const active = useRef<AbortController | null>(null);

  const finish = useCallback((controller: AbortController) => {
    if (active.current === controller) {
      active.current = null;
      setPhase('idle');
    }
  }, []);

  useEffect(() => {
    if (!available) return;
    const controller = new AbortController();
    active.current = controller;
    void api
      .coreUpdateStatus(false, controller.signal)
      .then(next => {
        if (controller.signal.aborted) return;
        setStatus(next);
        setError(null);
      })
      .catch(failure => {
        if (!controller.signal.aborted) setError(asError(failure));
      })
      .finally(() => finish(controller));
    return () => {
      active.current?.abort();
      active.current = null;
    };
  }, [api, available, finish]);

  if (!available) return null;

  const checking = phase === 'checking';
  const applying = phase === 'applying';
  const busy = phase !== 'idle' || !!status?.applying;
  const canApply = status?.can_apply ?? capability.can_apply;
  const cannotApplyReason = status?.cannot_apply_reason ?? capability.cannot_apply_reason;
  const forceReinstall = !!status?.latest_version && !status.has_update;

  const runAction = async (nextPhase: 'checking' | 'applying', run: (signal: AbortSignal) => Promise<void>) => {
    active.current?.abort();
    const controller = new AbortController();
    active.current = controller;
    setPhase(nextPhase);
    setError(null);
    try {
      await run(controller.signal);
    } catch (failure) {
      if (controller.signal.aborted) return;
      setError(asError(failure));
      toast('negative', t(nextPhase === 'checking' ? 'settings.coreUpdateCheckFailed' : 'settings.coreUpdateApplyFailed'), toastErrorDetail(failure, t));
    } finally {
      finish(controller);
    }
  };

  const check = (announce: boolean) =>
    runAction('checking', async signal => {
      const next = await api.coreUpdateStatus(true, signal);
      if (signal.aborted) return;
      setStatus(next);
      if (announce && next.latest_version) {
        toast(
          next.has_update ? 'neutral' : 'positive',
          next.has_update
            ? t('settings.coreUpdateAvailable', {latest: next.latest_version})
            : t('settings.coreUpdateUpToDateToast', {version: next.current_version})
        );
      }
    });

  const apply = (snapshot: CoreUpdateStatus) =>
    runAction('applying', async signal => {
      setConfirmOpen(false);
      const result = await api.applyCoreUpdate(forceReinstall, signal);
      if (signal.aborted) return;
      if (result.status === 'restarting') {
        await pause(RESTART_INITIAL_DELAY_MS, signal);
        let recovered = false;
        for (let attempt = 0; attempt < RESTART_MAX_ATTEMPTS; attempt++) {
          try {
            await api.version(signal);
            recovered = true;
            break;
          } catch {
            await pause(RESTART_POLL_INTERVAL_MS, signal);
          }
        }
        if (signal.aborted) return;
        if (!recovered) {
          toast('neutral', t('settings.coreUpdateRestartTimeout'));
          return;
        }
      }
      if (result.status !== 'up_to_date') {
        await refetchAll();
        if (signal.aborted) return;
      }
      const next = await api.coreUpdateStatus(false, signal).catch(failure => {
        if (!signal.aborted) setError(asError(failure));
      });
      if (signal.aborted) return;
      if (next) setStatus(next);
      toast(
        'positive',
        result.status === 'up_to_date'
          ? t('settings.coreUpdateUpToDateToast', {version: result.current_version ?? snapshot.current_version})
          : t('settings.coreUpdateDone', {version: result.installed_version ?? snapshot.latest_version ?? snapshot.current_version})
      );
    });

  const sourceLabel =
    status?.source === 'github_api' ? t('settings.coreUpdateSourceApi') : status?.source === 'github_web' ? t('settings.coreUpdateSourceWeb') : '—';

  const currentDisplay = status ? [status.current_version, shortHash(status.current_revision)].filter(Boolean).join(' · ') || '—' : '—';

  const items: KvItem[] = status
    ? [
        [t('settings.coreUpdateCurrent'), currentDisplay],
        [t('settings.coreUpdateTarget'), status.target],
        [t('settings.coreUpdateAsset'), status.asset_name],
        [t('settings.coreUpdateLatest'), status.latest_version ?? t('settings.coreUpdateUnchecked')],
        [t('settings.coreUpdateCheckedAt'), status.checked_at ? localTime(status.checked_at, locale) : t('settings.coreUpdateUnchecked')],
        [t('settings.coreUpdateSource'), sourceLabel],
        ...(status.published_at ? ([[t('settings.coreUpdatePublished'), localTime(status.published_at, locale)]] as KvItem[]) : []),
        ...(status.asset_size_bytes ? ([[t('settings.coreUpdateSize'), formatBytes(status.asset_size_bytes, locale)]] as KvItem[]) : []),
        ...(status.asset_sha256
          ? ([
              {
                label: t('settings.coreUpdateSha256'),
                value: shortHash(status.asset_sha256),
                full: status.asset_sha256
              }
            ] as KvItem[])
          : [])
      ]
    : [];

  return (
    <Card level={2} title={t(card.titleKey)} titleId={card.headingId}>
      <span className="rp-label">{t('settings.coreUpdateNote', {repo: status?.repo ?? capability.repo ?? 'Wcoom/honk-android'})}</span>
      <ErrorMessage error={error} onRetry={() => check(false)} />
      {!status && !error ? (
        <SkeletonGroup>
          <SkeletonBar width={220} />
          <SkeletonBar width={180} />
        </SkeletonGroup>
      ) : (
        status && (
          <>
            <div className="rp-cluster">
              {status.latest_version ? (
                <Light tone={status.has_update ? 'warn' : 'ok'}>
                  {status.has_update
                    ? t('settings.coreUpdateAvailable', {latest: status.latest_version})
                    : t('settings.coreUpdateUpToDate', {version: status.current_version})}
                </Light>
              ) : (
                <Light tone="muted">{t('settings.coreUpdateUnchecked')}</Light>
              )}
              {status.release_url && (
                <Link appearance="link" href={status.release_url} external>
                  {t('settings.coreUpdateOpenRelease')}
                </Link>
              )}
            </div>
            <Kv detail items={items} />
            {status.last_error && (
              <span className="rp-geodata-note negative" role="status">
                {t('ui.valuePair', {label: t('settings.coreUpdateLastError'), value: status.last_error.message})}
              </span>
            )}
            {status.notes && (
              <Disclosure title={t('settings.coreUpdateNotes')}>
                <pre className="rp-snippet">{status.notes}</pre>
              </Disclosure>
            )}
          </>
        )
      )}
      <div className="rp-cluster">
        <Button isPending={checking} isDisabled={busy} onPress={() => void check(true)}>
          {checking ? t('settings.coreUpdateChecking') : t('settings.coreUpdateCheck')}
        </Button>
        <ActionHelp reason={!canApply ? cannotApplyReason : null}>
          <Button
            accent={status?.has_update}
            isPending={applying}
            isDisabled={busy || status?.applying || !canApply || !status?.latest_version}
            onPress={() => setConfirmOpen(true)}
          >
            {applying ? t('settings.coreUpdateApplying') : forceReinstall ? t('settings.coreUpdateReinstall') : t('settings.coreUpdateApply')}
          </Button>
        </ActionHelp>
      </div>
      {confirmOpen && status && (
        <ConfirmDialog
          title={t('settings.coreUpdateConfirmTitle')}
          tone="accent"
          isOpen
          onCancel={() => setConfirmOpen(false)}
          confirmLabel={forceReinstall ? t('settings.coreUpdateReinstall') : t('settings.coreUpdateApply')}
          isPending={applying}
          onConfirm={() => void apply(status)}
        >
          <p className="rp-label">
            {t('settings.coreUpdateConfirmHelp', {
              latest: status.latest_version ?? status.current_version,
              asset: status.asset_name,
              path: status.executable_path ?? '—'
            })}
          </p>
        </ConfirmDialog>
      )}
    </Card>
  );
}
