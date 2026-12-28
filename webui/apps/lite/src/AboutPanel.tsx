import {Badge} from '@astryxdesign/core/Badge';
import {Button} from '@astryxdesign/core/Button';
import {Card} from '@astryxdesign/core/Card';
import {Divider} from '@astryxdesign/core/Divider';
import {Icon} from '@astryxdesign/core/Icon';
import {HStack, StackItem, VStack} from '@astryxdesign/core/Layout';
import {Link} from '@astryxdesign/core/Link';
import {Heading, Text} from '@astryxdesign/core/Text';
import {useToast} from '@astryxdesign/core/Toast';
import {useCallback, useContext, useEffect, useRef, useState} from 'react';
import {coreUpdateCapability} from '../../../src/api/coreUpdate';
import type {CoreUpdateStatus} from '../../../src/api/model';
import {pause} from '../../../src/api/wait';
import type {Connection} from './api';
import {docsHref} from './docs';
import {LocaleContext, useMessages} from './i18n';
import {invalidateReads, noticeText, useRead} from './state';
import {Feedback} from './ui';
import {BrandMark} from './ui/BrandMark';
import {EditDialog} from './ui/EditDialog';
import {RowEntrance} from './ui/motion';

const repository = 'https://github.com/Zakkaus/doona';

function CoreUpdateSection({connection}: {connection: Connection}) {
  const t = useMessages();
  const toast = useToast();
  const status = useRead(useCallback((signal?: AbortSignal) => connection.api.coreUpdateStatus(false, signal), [connection]));
  const [phase, setPhase] = useState<'idle' | 'checking' | 'applying'>('idle');
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [actionError, setActionError] = useState<unknown>();
  const action = useRef<AbortController | null>(null);
  useEffect(() => {
    return () => {
      action.current?.abort();
      action.current = null;
    };
  }, []);

  const current = status.data;
  const busy = phase !== 'idle' || !!current?.applying;
  const applying = phase === 'applying';
  const forceReinstall = !!current?.latest_version && !current.has_update;

  const runAction = async (nextPhase: 'checking' | 'applying', run: (signal: AbortSignal) => Promise<void>) => {
    action.current?.abort();
    const controller = new AbortController();
    action.current = controller;
    setPhase(nextPhase);
    setActionError(undefined);
    try {
      await run(controller.signal);
    } catch (error) {
      if (!controller.signal.aborted) setActionError(error);
    } finally {
      if (action.current === controller) {
        action.current = null;
        setPhase('idle');
      }
    }
  };

  const check = () =>
    runAction('checking', async signal => {
      const next = await connection.api.coreUpdateStatus(true, signal);
      if (!signal.aborted) status.setData(next);
    });

  const apply = (snapshot: CoreUpdateStatus) =>
    runAction('applying', async signal => {
      setConfirmOpen(false);
      const result = await connection.api.applyCoreUpdate(forceReinstall, signal);
      if (signal.aborted) return;
      if (result.status === 'restarting') {
        await pause(1500, signal);
        let recovered = false;
        for (let attempt = 0; attempt < 30; attempt++) {
          try {
            await connection.api.version(signal);
            recovered = true;
            break;
          } catch {
            await pause(1500, signal);
          }
        }
        if (signal.aborted) return;
        if (!recovered) {
          toast({body: t.coreUpdateRestartTimeout, type: 'info', isAutoHide: true});
          return;
        }
      }
      invalidateReads();
      await status.reload().catch(() => {});
      if (signal.aborted) return;
      toast({
        body:
          result.status === 'up_to_date'
            ? noticeText(t.coreUpdateUpToDate, {version: result.current_version ?? snapshot.current_version})
            : noticeText(t.coreUpdateDone, {version: result.installed_version ?? snapshot.latest_version ?? snapshot.current_version}),
        type: 'info',
        isAutoHide: true
      });
    });

  const rows = [
    {label: t.coreUpdateCurrent, value: current?.current_version ?? (status.loading ? t.loading : t.unknown)},
    {label: t.coreUpdateLatest, value: current?.latest_version ?? (status.loading ? t.loading : t.coreUpdateUnchecked)}
  ];
  const failure = actionError ?? status.error;

  return (
    <VStack gap={3}>
      <HStack gap={2} vAlign="center" wrap="wrap">
        <Heading level={2}>{t.coreUpdate}</Heading>
        {current?.latest_version && (
          <Badge
            label={
              current.has_update
                ? noticeText(t.coreUpdateAvailable, {latest: current.latest_version})
                : noticeText(t.coreUpdateUpToDate, {version: current.current_version})
            }
            variant={current.has_update ? 'warning' : 'success'}
          />
        )}
      </HStack>
      <Card padding={0} width="100%" variant="muted">
        <VStack gap={0}>
          {rows.map((row, index) => (
            <VStack key={row.label} gap={0}>
              {index > 0 && <Divider variant="subtle" />}
              <HStack padding={4} gap={3} vAlign="start">
                <StackItem size="fill">
                  <Text type="label">{row.label}</Text>
                </StackItem>
                <Text color="secondary" style={{overflowWrap: 'anywhere', minWidth: 0}}>
                  {row.value}
                </Text>
              </HStack>
            </VStack>
          ))}
        </VStack>
      </Card>
      <HStack gap={2} wrap="wrap" vAlign="center">
        <Button label={phase === 'checking' ? t.coreUpdateChecking : t.coreUpdateCheck} variant="secondary" onClick={() => void check()} isDisabled={busy} />
        <Button
          label={applying ? t.coreUpdateApplying : forceReinstall ? t.coreUpdateReinstall : t.coreUpdateApply}
          onClick={() => setConfirmOpen(true)}
          isDisabled={busy || !current?.can_apply || !current.latest_version}
        />
        {current?.release_url && (
          <Link href={current.release_url} isExternalLink isStandalone>
            {t.coreUpdateOpenRelease}
          </Link>
        )}
      </HStack>
      {!!failure && <Feedback notice={{error: failure}} />}
      {current && (
        <EditDialog
          open={confirmOpen}
          title={t.coreUpdateConfirmTitle}
          close={() => setConfirmOpen(false)}
          pending={applying}
          confirm={() => void apply(current)}
          label={forceReinstall ? t.coreUpdateReinstall : t.coreUpdateApply}
          cancelLabel={t.cancel}
        >
          <Text>{noticeText(t.coreUpdateConfirmHelp, {latest: current.latest_version ?? current.current_version})}</Text>
        </EditDialog>
      )}
    </VStack>
  );
}

export function AboutPanel({connection}: {connection: Connection}) {
  const t = useMessages();
  const locale = useContext(LocaleContext);
  const version = useRead(useCallback((signal?: AbortSignal) => connection.api.version(signal), [connection]));
  const engine = version.data?.engine;
  const rows = [
    {label: t.address, value: connection.address === 'mock' ? t.demoName : connection.address},
    {label: t.aboutBackend, value: engine ? `${engine.name} ${engine.version}` : version.loading ? t.loading : t.unknown}
  ];
  const coreUpdateAvailable = coreUpdateCapability(connection.capabilities)?.available === true;

  return (
    <VStack gap={4}>
      <HStack gap={3} vAlign="center">
        <Icon icon={BrandMark} size="lg" style={{width: 'var(--spacing-12)', height: 'var(--spacing-12)'}} />
        <VStack gap={1}>
          <HStack gap={2} vAlign="center" wrap="wrap">
            <Heading level={2}>{t.app}</Heading>
            <Badge label={`v${import.meta.env.VITE_DOONA_VERSION}`} variant="neutral" />
          </HStack>
          <Text type="supporting" color="secondary">
            {t.aboutTagline}
          </Text>
        </VStack>
      </HStack>
      <HStack gap={4} wrap="wrap">
        <Link href={docsHref(locale)} isExternalLink isStandalone>
          {t.aboutGuide}
        </Link>
        <Link href={repository} isExternalLink isStandalone>
          GitHub
        </Link>
        <Link href={`${repository}/releases`} isExternalLink isStandalone>
          {t.aboutReleases}
        </Link>
      </HStack>
      <VStack gap={3}>
        <Heading level={2}>{t.aboutConnection}</Heading>
        <Card padding={0} width="100%" variant="muted">
          <RowEntrance>
            <VStack as="ul" role="list" gap={0}>
              {rows.map((row, index) => (
                <VStack key={row.label} as="li" gap={0}>
                  {index > 0 && <Divider variant="subtle" />}
                  <HStack padding={4} gap={3} vAlign="start">
                    <StackItem size="fill">
                      <Text type="label">{row.label}</Text>
                    </StackItem>
                    <Text color="secondary" style={{overflowWrap: 'anywhere', minWidth: 0}}>
                      {row.value}
                    </Text>
                  </HStack>
                </VStack>
              ))}
            </VStack>
          </RowEntrance>
        </Card>
        {!!version.error && <Feedback notice={{error: version.error}} />}
      </VStack>
      {coreUpdateAvailable && <CoreUpdateSection connection={connection} />}
    </VStack>
  );
}
