import type { ApprovalGrantDetails, ApprovalGrantMode, ApprovalGrantPreview, ApprovalGrantResult, TurboLane } from '../../shared/eventa/terminal-approval'

import { beforeEach, describe, expect, it, vi } from 'vitest'
import { effectScope, ref } from 'vue'

import { sessionApprovalGrant, sessionApprovalGrantDetails, sessionApprovalGrantPreview } from '../../shared/eventa/terminal-approval'
import { useSessionApproval } from './use-session-approval'

const {
  detailsInvoke,
  previewInvoke,
  grantInvoke,
  trackSettingsChanged,
  deviceSettingRef,
} = vi.hoisted(() => ({
  detailsInvoke: vi.fn<(_input: { sessionId: string, lane: TurboLane }) => Promise<ApprovalGrantDetails>>(),
  previewInvoke: vi.fn<(_input: { sessionId: string, lane: TurboLane, mode: Exclude<ApprovalGrantMode, 'ask'>, allowedApps?: string[] }) => Promise<ApprovalGrantPreview>>(),
  grantInvoke: vi.fn<(_input: { sessionId: string, lane: TurboLane, mode: ApprovalGrantMode, token?: string, allowedApps?: string[] }) => Promise<ApprovalGrantResult>>(),
  trackSettingsChanged: vi.fn(),
  deviceSettingRef: { value: [] as unknown },
}))

vi.mock('@proj-airi/electron-vueuse', () => ({
  useElectronEventaInvoke: (eventa: unknown) => {
    if (eventa === sessionApprovalGrantDetails)
      return detailsInvoke
    if (eventa === sessionApprovalGrantPreview)
      return previewInvoke
    if (eventa === sessionApprovalGrant)
      return grantInvoke
    throw new Error('Unexpected eventa invoke')
  },
}))

vi.mock('@proj-airi/stage-shared/storage', () => ({
  defineDeviceSetting: vi.fn(),
  useDeviceSetting: () => ref(deviceSettingRef.value),
}))

vi.mock('@proj-airi/stage-ui/composables/use-analytics', () => ({
  useAnalytics: () => ({ trackSettingsChanged }),
}))

vi.mock('vue-i18n', () => ({
  useI18n: () => ({ t: (key: string) => key }),
}))

describe('useSessionApproval multi-app Auto scope', () => {
  let storedComputerUse: ApprovalGrantDetails

  beforeEach(() => {
    storedComputerUse = { mode: 'ask' }
    deviceSettingRef.value = []
    trackSettingsChanged.mockReset()
    detailsInvoke.mockReset().mockImplementation(async ({ lane }) => (
      lane === 'computer_use' ? storedComputerUse : { mode: 'ask' }
    ))
    previewInvoke.mockReset().mockImplementation(async ({ allowedApps }) => ({
      token: allowedApps?.length ? 'preview-token-multi' : 'preview-token-initial',
      appName: allowedApps?.[0] ?? 'Notes',
      ...(allowedApps?.length ? { allowedApps } : {}),
      availableApps: ['Notes', 'Google Chrome'],
    }))
    grantInvoke.mockReset().mockImplementation(async ({ mode, allowedApps }) => {
      storedComputerUse = {
        mode,
        appName: allowedApps?.[0] ?? 'Notes',
        ...(allowedApps?.length ? { allowedApps } : {}),
      }
      return mode
    })
  })

  it('selects multiple apps, adds a custom app, refreshes the preview token, and grants the whitelist', async () => {
    const scope = effectScope()
    const approval = scope.run(() => useSessionApproval(() => 'session-b'))!
    await approval.refresh()

    await approval.choose('computer_use', 'auto')
    expect(approval.consent.value).toMatchObject({
      lane: 'computer_use',
      mode: 'auto',
      availableApps: ['Notes', 'Google Chrome'],
      selectedApps: ['Notes'],
    })

    // Unchecking the last selected app is ignored so the whitelist stays non-empty.
    approval.toggleConsentApp('Notes')
    expect(approval.consent.value?.selectedApps).toEqual(['Notes'])

    approval.toggleConsentApp('Google Chrome')
    approval.addConsentApp('  Code.exe  ')
    expect(approval.consent.value?.selectedApps).toEqual(['Notes', 'Google Chrome', 'Code.exe'])
    expect(approval.consent.value?.availableApps).toEqual(['Notes', 'Google Chrome', 'Code.exe'])

    await approval.agree()

    expect(previewInvoke).toHaveBeenLastCalledWith({
      sessionId: 'session-b',
      lane: 'computer_use',
      mode: 'auto',
      allowedApps: ['Notes', 'Google Chrome', 'Code.exe'],
    })
    expect(grantInvoke).toHaveBeenCalledWith({
      sessionId: 'session-b',
      lane: 'computer_use',
      mode: 'auto',
      token: 'preview-token-multi',
      allowedApps: ['Notes', 'Google Chrome', 'Code.exe'],
    })
    expect(approval.details.value.computer_use).toMatchObject({
      mode: 'auto',
      allowedApps: ['Notes', 'Google Chrome', 'Code.exe'],
    })
    scope.stop()
  })

  it('opens an edit preview seeded with the active app whitelist and invokes onGrantApplied on full mode', async () => {
    const onGrantApplied = vi.fn()
    const scope = effectScope()
    const approval = scope.run(() => useSessionApproval(() => 'session-c', { onGrantApplied }))!

    storedComputerUse = { mode: 'auto', appName: 'Notes', allowedApps: ['Notes', 'Code.exe'] }
    await approval.refresh()
    await approval.editComputerUseApps()

    expect(previewInvoke).toHaveBeenCalledWith({
      sessionId: 'session-c',
      lane: 'computer_use',
      mode: 'auto',
      allowedApps: ['Notes', 'Code.exe'],
    })
    expect(approval.consent.value?.selectedApps).toEqual(['Notes', 'Code.exe'])

    await approval.choose('computer_use', 'full')
    await approval.agree()
    expect(onGrantApplied).toHaveBeenCalledWith('computer_use', 'full')
    scope.stop()
  })
})
