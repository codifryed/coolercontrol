// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { defineStore } from 'pinia'
import { mdiAlertOutline } from '@mdi/js'
import { appendLogChunk, chunkIssueLevel, type LogLine } from '@/stores/logLines.ts'
import { Device, DeviceType, type UID } from '@/models/Device'
import DaemonClient from '@/stores/DaemonClient'
import { ChannelInfo } from '@/models/ChannelInfo'
import { DeviceResponseDTO, StatusResponseDTO } from '@/stores/DataTransferModels'
import { defineAsyncComponent, inject, Ref, ref, shallowRef, triggerRef } from 'vue'
import { useConfirm } from '@/shell/confirm'
import { useToast } from '@/shell/toast'
import { ErrorResponse } from '@/models/ErrorResponse'
import { useDialog } from '@/shell/dialog'
import { fetchEventSource } from '@microsoft/fetch-event-source'
import { plainToInstance } from 'class-transformer'
import { HealthCheck } from '@/models/HealthCheck.ts'
import { DaemonStatus, useDaemonState } from '@/stores/DaemonState.ts'
import { showLoadingOverlay } from '@/components/loadingOverlay.ts'
import { waitForDaemon } from '@/stores/restartWait.ts'
import { loginRefusalReason } from '@/stores/loginRefusal.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import {
    AlertLog,
    AlertsDTO,
    alertToast,
    AlertState,
    takeAlertLog,
    unseenAlertLogs,
} from '@/models/Alert.ts'
import {
    DeviceHealthDTO,
    FailsafeDelta,
    SourceDelta,
    UnreachableDelta,
} from '@/models/DeviceHealth.ts'
import { SystemEventDTO } from '@/models/PowerProfile.ts'
import {
    AmdGpuOverdriveStatus,
    type OverdriveToast,
    overdriveEventIsOutcome,
    overdriveMessageText,
    overdriveOutcomeToast,
} from '@/models/AmdGpuOverdrive.ts'
import { TempInfo } from '@/models/TempInfo.ts'
import { Emitter, EventType } from 'mitt'
import { ModeActivated } from '@/models/Mode.ts'
import { useI18n } from 'vue-i18n'
import { ChannelStatus, TempStatus } from '@/models/Status.ts'
import { PluginDto, HasUiDto } from '@/models/Plugins.ts'

export interface ChannelValues {
    temp?: string
    rpm?: string
    duty?: string
    freq?: string
    watts?: string
}

export const DEFAULT_NAME_STRING_LENGTH: number = 40

export const useDeviceStore = defineStore('device', () => {
    const devices = new Map<UID, Device>()
    const CONFIG_DAEMON_ADDRESS = 'daemonAddress'
    const CONFIG_DAEMON_PORT = 'daemonPort'
    const CONFIG_DAEMON_SSL_ENABLED = 'daemonSslEnabled'
    let daemonClient = new DaemonClient(getDaemonAddress(), getDaemonPort(), getDaemonSslEnabled())
    daemonClient.setUnauthorizedCallback(unauthorizedCallback)
    daemonClient.setChangedOnDiskCallback(changedOnDiskCallback)
    const confirm = useConfirm()
    const passwordDialog = defineAsyncComponent(() => import('../components/PasswordDialog.vue'))
    const accessTokensDialog = defineAsyncComponent(
        () => import('../components/AccessTokensDialog.vue'),
    )
    const configBackupsDialog = defineAsyncComponent(
        () => import('../components/ConfigBackupsDialog.vue'),
    )
    const dialog = useDialog()
    const toast = useToast()
    const emitter: Emitter<Record<EventType, any>> = inject('emitter')!
    const reloadAfterTimeoutThreshold: number = 30_000 // ms
    const reloadAfterShownThreshold: number = 7_000 // ms
    let appShownTimestamp: number = 0
    let appHiddenTimestamp: number = 0
    const appStartTime = Date.now()
    const showLoginMessageThreshold: number = 3_000 // ms
    let chromeNetworkErrorCount: number = 0
    const chromeNetworkErrorThreshold: number = 7
    let sessionExpiredHandled: boolean = false
    // Set only when no service worker is carrying notifications, so they are never raised twice.
    let inPageNotificationsEnabled: boolean = false
    const { t } = useI18n()

    const currentDeviceStatus = shallowRef(new Map<UID, Map<string, ChannelValues>>())
    const loggedIn: Ref<boolean> = ref(false)
    const isDefaultPasswd: Ref<boolean> = ref(true)
    const accessDenied: Ref<boolean> = ref(false)
    const accessDeniedReason: Ref<string> = ref('')
    const logLines: Ref<LogLine[]> = ref([])
    // One for the whole system.
    const amdGpuOverdrive: Ref<AmdGpuOverdriveStatus | undefined> = ref()
    const plugins: Ref<PluginDto[]> = ref([])
    const pluginUiInfo: Ref<Map<string, HasUiDto>> = ref(new Map())

    function allDevices(): IterableIterator<Device> {
        return devices.values()
    }

    function sleep(ms: number): Promise<number> {
        return new Promise((r) => setTimeout(r, ms))
    }

    async function waitAndReload(wait_secs: number = 3): Promise<void> {
        showLoadingOverlay({ text: t('common.restarting') })
        const daemonState = useDaemonState()
        await waitForDaemon({
            waitSecs: wait_secs,
            isConnected: () => daemonState.connected,
            // Safe mode loads no status stream, so `connected` never turns true there.
            probe: daemonClient.safeMode ? () => daemonClient.handshake(true) : undefined,
            sleep,
        })
        reloadUI(true)
    }

    function reloadUI(force: boolean = false): void {
        if (force && isQtApp()) {
            // Qt's forceRefresh also clears the WebEngine cache.
            // @ts-ignore
            const ipc = window.ipc
            try {
                ipc.forceRefresh()
            } catch (_) {
                // An older desktop app can connect to a newer daemon that serves this UI, and
                // desktop apps before forceRefresh lack it.
                console.error(
                    'Could not force refresh the UI. Please restart the desktop application.',
                )
                window.location.reload()
            }
        } else {
            window.location.reload()
        }
    }

    function toTitleCase(str: string): string {
        return str.replace(
            /\w\S*/g,
            (txt: string) => txt.charAt(0).toUpperCase() + txt.substring(1).toLowerCase(),
        )
    }

    function limitStringLength(str: string, limit: number): string {
        return str.substring(0, limit)
    }

    function sanitizeString(str: string, lengthLimit: number = DEFAULT_NAME_STRING_LENGTH): string {
        return limitStringLength(str.trim(), lengthLimit)
    }

    function round(value: number, precision: number = 0): number {
        const multiplier = Math.pow(10, precision)
        return Math.round(value * multiplier) / multiplier
    }

    function getREMSize(rem: number): number {
        const fontSize = window.getComputedStyle(document.querySelector('html')!).fontSize
        return parseFloat(fontSize) * rem
    }

    // Canvas text does not inherit CSS, so charts take the page's resolved font stack.
    function getFontFamily(): string {
        return window.getComputedStyle(document.documentElement).fontFamily
    }

    // The live-reading face, --font-numeric, for readings drawn on a chart.
    function getNumericFontFamily(): string {
        return window
            .getComputedStyle(document.documentElement)
            .getPropertyValue('--font-numeric')
            .trim()
    }

    function isQtApp(): boolean {
        return 'ipc' in window
    }

    function isSafariWebKit(): boolean {
        return /apple computer/.test(navigator.vendor.toLowerCase())
    }

    function connectToQtIPC(): void {
        try {
            if (!('qt' in window)) {
                return
            }
            function loadScript(src: string, onload: () => void) {
                let script = document.createElement('script')
                // @ts-ignore
                script.onload = onload
                    ? onload
                    : function (e) {
                          // @ts-ignore
                          console.log(e.target.src + ' is loaded.')
                      }
                script.src = src
                script.async = false
                document.head.appendChild(script)
            }
            // Served by the daemon: Qt WebEngine 6.140+ blocks remote pages from loading qrc.
            loadScript('/qwebchannel.js', (): void => {
                // @ts-ignore
                new QWebChannel(qt.webChannelTransport, async function (channel: any) {
                    // @ts-ignore
                    window.ipc = channel.objects.ipc
                    console.debug('Connected to Qt WebChannel, ready to send/receive messages!')
                })
            })
        } catch (e) {
            console.debug('Could not connect to Qt: ' + e)
        }
    }

    function sortDevices(dto: DeviceResponseDTO): void {
        dto.devices.sort((a, b) => {
            const aTypeOrdinal = Object.values(DeviceType).indexOf(a.type)
            const bTypeOrdinal = Object.values(DeviceType).indexOf(b.type)
            if (aTypeOrdinal > bTypeOrdinal) {
                return 1
            } else if (aTypeOrdinal < bTypeOrdinal) {
                return -1
            } else if (a.type_index > b.type_index) {
                return 1
            } else if (a.type_index < b.type_index) {
                return -1
            } else {
                return 0
            }
        })
    }

    function sortChannels(device: Device): void {
        if (device.info?.channels) {
            device.info.channels = new Map<string, ChannelInfo>(
                [...device.info.channels.entries()].sort(([c1name, c1i], [c2name, c2i]) => {
                    const channelTypeCompare = getChannelPrio(c1i) - getChannelPrio(c2i)
                    return channelTypeCompare === 0
                        ? c1name.localeCompare(c2name, undefined, {
                              numeric: true,
                              sensitivity: 'base',
                          })
                        : channelTypeCompare
                }),
            )
        }
        if (device.info?.temps) {
            device.info.temps = new Map<string, TempInfo>(
                [...device.info.temps.entries()].sort(([c1name], [c2name]) => {
                    return c1name.localeCompare(c2name, undefined, {
                        numeric: true,
                        sensitivity: 'base',
                    })
                }),
            )
        }
    }

    // Must be called after the settingsStore is loaded.
    function reSortDevicesByMenuOrder(allStatuses: boolean = false): void {
        const settingsStore = useSettingsStore()
        if (settingsStore.menuOrder.length > 0) {
            const deviceEntriesToSort = [...devices]
            const getDeviceIndex = (deviceEntry: [UID, Device]) => {
                const index = settingsStore.menuOrder.findIndex(
                    (menuItem) => menuItem.id === deviceEntry[0],
                )
                return index >= 0 ? index : Number.MAX_SAFE_INTEGER
            }
            deviceEntriesToSort.sort(
                (a: [UID, Device], b: [UID, Device]) => getDeviceIndex(a) - getDeviceIndex(b),
            )

            deviceEntriesToSort.forEach((deviceEntry: [UID, Device]) => {
                const menuOrderItem = settingsStore.menuOrder.find(
                    (item) => item.id === deviceEntry[0],
                )
                if (menuOrderItem?.children?.length) {
                    const device = deviceEntry[1]
                    const getIndex = (channelName: string) => {
                        const index = menuOrderItem.children.indexOf(`${device.uid}_${channelName}`)
                        return index >= 0 ? index : Number.MAX_SAFE_INTEGER
                    }
                    if (device.info?.channels) {
                        device.info.channels = new Map<string, ChannelInfo>(
                            [...device.info.channels.entries()].sort(
                                ([c1name, _c1i], [c2name, _c2i]) =>
                                    getIndex(c1name) - getIndex(c2name),
                            ),
                        )
                    }
                    if (device.info?.temps) {
                        device.info.temps = new Map<string, TempInfo>(
                            [...device.info.temps.entries()].sort(
                                ([c1name], [c2name]) => getIndex(c1name) - getIndex(c2name),
                            ),
                        )
                    }
                    if (allStatuses) {
                        device.status_history.forEach((status) => {
                            status.channels.sort(
                                (a: ChannelStatus, b: ChannelStatus) =>
                                    getIndex(a.name) - getIndex(b.name),
                            )
                            status.temps.sort(
                                (a: TempStatus, b: TempStatus) =>
                                    getIndex(a.name) - getIndex(b.name),
                            )
                        })
                    }
                }
            })
            devices.clear()
            for (const deviceEntry of deviceEntriesToSort) {
                devices.set(deviceEntry[0], deviceEntry[1])
            }
        }
    }

    function getChannelPrio(channelInfo: ChannelInfo): number {
        if (channelInfo.speed_options != null) {
            return 11
        } else if (channelInfo.lighting_modes.length > 0) {
            return 12
        } else if (channelInfo.lcd_info != null) {
            return 13
        } else if (channelInfo.label?.toLowerCase().includes('freq')) {
            return 1
        } else if (channelInfo.label?.toLowerCase().includes('power')) {
            return 2
        } else if (channelInfo.label?.toLowerCase().includes('load')) {
            return 3
        }
        return 14
    }

    // Saves refused together, as a burst of setting changes is, share one notice.
    const CHANGED_ON_DISK_NOTICE_GAP: number = 10_000 // ms
    let changedOnDiskNoticeAt: number = -CHANGED_ON_DISK_NOTICE_GAP

    function changedOnDiskCallback(): void {
        const now = Date.now()
        if (now - changedOnDiskNoticeAt < CHANGED_ON_DISK_NOTICE_GAP) return
        changedOnDiskNoticeAt = now
        toast.add({
            severity: 'error',
            summary: t('views.configHealth.notSaved'),
            detail: t('views.configHealth.changedOnDisk'),
            life: 15_000,
        })
    }

    async function unauthorizedCallback(error: any): Promise<void> {
        if (error.response?.status === 401) {
            handleSessionExpired()
        }
    }

    function handleSessionExpired(): void {
        if (sessionExpiredHandled) return
        sessionExpiredHandled = true
        loggedIn.value = false
        toast.add({
            severity: 'warn',
            summary: t('device_store.unauthorized.summary'),
            detail: t('device_store.unauthorized.detail'),
            life: 3000,
        })
        setTimeout(() => reloadUI(true), 500)
    }

    // Qt may start hidden in the tray; a login prompt or refusal must be visible.
    async function showDesktopWindow(): Promise<void> {
        const thisStore = useDeviceStore()
        if (thisStore.isQtApp()) {
            // @ts-ignore
            const ipc = window.ipc
            await ipc.loadFinished()
            await ipc.forceShow()
        }
    }

    async function requestPasswd(retryCount: number = 1): Promise<boolean> {
        await showDesktopWindow()
        return new Promise((resolve) => {
            dialog.open(passwordDialog, {
                props: {
                    header: t('auth.enterPassword'),
                    position: 'center',
                    modal: false,
                    dismissableMask: false,
                    closable: false,
                },
                data: {
                    setPasswd: false,
                },
                onClose: (options: any) => {
                    // Defer async work to allow dialog to fully close and clean up modal mask
                    setTimeout(async () => {
                        if (options.data && options.data.passwd) {
                            const loginResult = await daemonClient.login(options.data.passwd)
                            if (loginResult === true) {
                                loggedIn.value = true
                                isDefaultPasswd.value = false
                                localStorage.setItem('isDefaultPasswd', 'false')
                                console.info('Login successful')
                                resolve(true)
                                return
                            }
                            if (loginResult.status === 429) {
                                toast.add({
                                    severity: 'warn',
                                    summary: t('device_store.login.rate_limited.summary'),
                                    detail: loginResult.error,
                                    life: 30000,
                                })
                                accessDenied.value = true
                                resolve(false)
                                return
                            }
                            toast.add({
                                severity: 'error',
                                summary: t('device_store.login.failed.summary'),
                                detail: t('device_store.login.failed.detail'),
                                life: 3000,
                            })
                            if (retryCount > 2) {
                                console.info('Login failed')
                                accessDenied.value = true
                                resolve(false)
                                return
                            }
                            resolve(await requestPasswd(++retryCount))
                            return
                        }
                        accessDenied.value = true
                        resolve(false)
                    }, 0)
                },
            })
        })
    }

    function getDaemonAddress(): string {
        const defaultAddress: string = window.location.hostname
        return localStorage.getItem(CONFIG_DAEMON_ADDRESS) || defaultAddress
    }

    function setDaemonAddress(address: string): void {
        localStorage.setItem(CONFIG_DAEMON_ADDRESS, address)
    }

    function clearDaemonAddress(): void {
        localStorage.removeItem(CONFIG_DAEMON_ADDRESS)
    }

    function getDaemonPort(): number {
        const defaultPort: string =
            window.location.port || (window.location.protocol === 'https:' ? '443' : '80')
        return parseInt(localStorage.getItem(CONFIG_DAEMON_PORT) || defaultPort)
    }

    function setDaemonPort(port: number): void {
        localStorage.setItem(CONFIG_DAEMON_PORT, port.toString())
    }

    function clearDaemonPort(): void {
        localStorage.removeItem(CONFIG_DAEMON_PORT)
    }

    function getDaemonSslEnabled(): boolean {
        const defaultSslEnabled: boolean = window.location.protocol === 'https:'
        return localStorage.getItem(CONFIG_DAEMON_SSL_ENABLED) != null
            ? localStorage.getItem(CONFIG_DAEMON_SSL_ENABLED) === 'true'
            : defaultSslEnabled
    }

    function setDaemonSslEnabled(sslEnabled: boolean): void {
        localStorage.setItem(CONFIG_DAEMON_SSL_ENABLED, sslEnabled.toString())
    }

    function clearDaemonSslEnabled(): void {
        localStorage.removeItem(CONFIG_DAEMON_SSL_ENABLED)
    }

    function appAgeMilli(): number {
        return Date.now() - appStartTime
    }

    function isChromeNetworkError(err: any): boolean {
        return err.message.includes('network error')
    }

    async function login(): Promise<boolean> {
        const sessionIsValid = await daemonClient.sessionIsValid()
        if (sessionIsValid) {
            loggedIn.value = true
            // A valid session guarantees a non-default password; localStorage may be stale.
            isDefaultPasswd.value = false
            localStorage.setItem('isDefaultPasswd', 'false')
            console.info('Login Session still valid')
            if (appAgeMilli() > showLoginMessageThreshold) {
                toast.add({
                    severity: 'info',
                    summary: t('layout.topbar.login'),
                    detail: t('layout.topbar.loginSuccessful'),
                    life: 1500,
                })
            }
            if (isDefaultPasswd.value) {
                await promptDefaultPasswdChange()
            }
            return true
        }
        const defaultLoginResult = await daemonClient.login()
        if (defaultLoginResult === true) {
            loggedIn.value = true
            isDefaultPasswd.value = true
            localStorage.setItem('isDefaultPasswd', 'true')
            console.info('Login successful')
            if (appAgeMilli() > showLoginMessageThreshold) {
                toast.add({
                    severity: 'info',
                    summary: t('layout.topbar.login'),
                    detail: t('layout.topbar.loginSuccessful'),
                    life: 1500,
                })
            }
            await promptDefaultPasswdChange()
            return true
        }
        if (defaultLoginResult.status === 429) {
            toast.add({
                severity: 'warn',
                summary: t('device_store.login.rate_limited.summary'),
                detail: defaultLoginResult.error,
                life: 8000,
            })
            accessDenied.value = true
            return false
        }
        const refusalReason = loginRefusalReason(defaultLoginResult)
        if (refusalReason != null) {
            await showDesktopWindow()
            accessDeniedReason.value = refusalReason
            accessDenied.value = true
            return false
        }
        return await requestPasswd()
    }

    async function setPasswd(): Promise<void> {
        dialog.open(passwordDialog, {
            props: {
                header: t('auth.setNewPassword'),
                position: 'center',
                modal: true,
                dismissableMask: false,
            },
            data: {
                setPasswd: true,
                onVerifyCurrentPassword: async (currentPasswd: string): Promise<string | null> => {
                    const result = await daemonClient.setPasswd(currentPasswd, currentPasswd)
                    if (result instanceof ErrorResponse) {
                        return result.error
                    }
                    await daemonClient.login(currentPasswd)
                    return null
                },
                onSubmit: async (currentPasswd: string, passwd: string): Promise<string | null> => {
                    const response = await daemonClient.setPasswd(currentPasswd, passwd)
                    if (response instanceof ErrorResponse) {
                        return response.error
                    }
                    isDefaultPasswd.value = false
                    localStorage.setItem('isDefaultPasswd', 'false')
                    await daemonClient.login(passwd)
                    toast.add({
                        severity: 'success',
                        summary: t('device_store.password.set_success.summary'),
                        detail: t('device_store.password.set_success.detail'),
                        life: 3000,
                    })
                    return null
                },
            },
            onClose: async (_options: any) => {},
        })
    }

    function showConfigBackups(): void {
        dialog.open(configBackupsDialog, {
            props: {
                header: t('views.backups.title'),
                position: 'center',
                modal: true,
                dismissableMask: true,
            },
        })
    }

    async function manageTokens(): Promise<void> {
        dialog.open(accessTokensDialog, {
            props: {
                header: t('auth.accessTokens'),
                position: 'center',
                modal: true,
                dismissableMask: false,
            },
        })
    }

    async function promptDefaultPasswdChange(): Promise<void> {
        const thisStore = useDeviceStore()
        if (thisStore.isQtApp()) {
            // The desktop app window should be shown if user needs to set a new password
            // @ts-ignore
            const ipc = window.ipc
            await ipc.loadFinished()
            await ipc.forceShow()
        }
        return new Promise((resolve) => {
            dialog.open(passwordDialog, {
                props: {
                    header: t('auth.setNewPassword'),
                    position: 'center',
                    modal: false,
                    dismissableMask: false,
                    closable: false,
                },
                data: {
                    setPasswd: true,
                    currentPasswd: daemonClient.defaultPasswd,
                    promptMessage: t('auth.changeDefaultPassword'),
                    onSubmit: async (
                        currentPasswd: string,
                        passwd: string,
                    ): Promise<string | null> => {
                        const response = await daemonClient.setPasswd(currentPasswd, passwd)
                        if (response instanceof ErrorResponse) {
                            return response.error
                        }
                        isDefaultPasswd.value = false
                        localStorage.setItem('isDefaultPasswd', 'false')
                        await daemonClient.login(passwd)
                        toast.add({
                            severity: 'success',
                            summary: t('device_store.password.set_success.summary'),
                            detail: t('device_store.password.set_success.detail'),
                            life: 3000,
                        })
                        return null
                    },
                },
                onClose: (_options: any) => {
                    resolve()
                },
            })
        })
    }

    async function logout(): Promise<void> {
        await daemonClient.logout()
        loggedIn.value = false
        console.info('Admin Logged Out')
        toast.add({
            severity: 'info',
            summary: t('device_store.logout.summary'),
            detail: t('device_store.logout.detail'),
            life: 3000,
        })
    }

    async function health(): Promise<HealthCheck> {
        return await daemonClient.health()
    }

    async function loadLogs(): Promise<void> {
        logLines.value = appendLogChunk([], await daemonClient.logs())
    }

    async function acknowledgeIssues(): Promise<void> {
        return await daemonClient.acknowledgeIssues()
    }

    async function handshake(): Promise<boolean> {
        console.info('Performing Handshake')
        return await daemonClient.handshake()
    }

    async function initializeDevices(): Promise<boolean> {
        console.info('Initializing Devices')
        const dto = await daemonClient.requestDevices()
        if (dto.devices.length === 0) {
            console.warn('There are no available devices!')
        }
        sortDevices(dto)
        for (const device of dto.devices) {
            if (device.lc_info?.unknown_asetek) {
                setTimeout(async () => {
                    const settingsStore = useSettingsStore()
                    while (settingsStore.showOnboarding) {
                        await sleep(1000)
                    }
                    confirm.require({
                        group: 'AseTek690',
                        message: `${device.type_index}`,
                        header: t('device_store.asetek.header'),
                        icon: mdiAlertOutline,
                        acceptLabel: t('components.aseTek690.acceptLabel'),
                        rejectLabel: t('components.aseTek690.rejectLabel'),
                        accept: async () => {
                            console.debug(`Setting device ${device.uid} as a Legacy 690`)
                            await handleAseTekResponse(device.uid, true)
                        },
                        reject: async () => {
                            console.debug(`Setting device ${device.uid} as a EVGA CLC`)
                            await handleAseTekResponse(device.uid, false)
                        },
                    })
                })
            }
            sortChannels(device)
            devices.set(device.uid, device)
        }
        await loadCompleteStatusHistory()
        console.debug('Initialized with devices:')
        console.debug(devices)
        return true
    }

    async function loadAllPlugins(): Promise<void> {
        const pluginsDto = await daemonClient.loadPlugins()
        plugins.value = pluginsDto.plugins
        const uiMap = new Map<string, HasUiDto>()
        for (const plugin of pluginsDto.plugins) {
            const uiInfo = await daemonClient.hasPluginUi(plugin.id)
            uiMap.set(plugin.id, uiInfo)
        }
        pluginUiInfo.value = uiMap
        console.debug('Loaded plugins:', plugins.value)
    }

    async function handleAseTekResponse(deviceUID: UID, isLegacy690: boolean): Promise<void> {
        const response = await daemonClient.setAseTekDeviceType(deviceUID, isLegacy690)
        if (response instanceof ErrorResponse) {
            toast.add({
                severity: 'error',
                summary: t('device_store.asetek.error.summary'),
                detail: response.error + ' - ' + t('device_store.asetek.error.detail'),
                life: 4000,
            })
            return
        }
        const msg = isLegacy690
            ? t('device_store.asetek.success.detail_legacy')
            : t('device_store.asetek.success.detail_evga')
        toast.add({
            severity: 'success',
            summary: t('device_store.asetek.success.summary'),
            detail: msg,
            life: 3000,
        })
        if (isLegacy690) {
            await daemonClient.shutdownDaemon()
            await waitAndReload()
        }
    }

    async function loadCompleteStatusHistory(): Promise<void> {
        const allStatusesDto = await daemonClient.completeStatusHistory()
        for (const dtoDevice of allStatusesDto.devices) {
            if (devices.has(dtoDevice.uid)) {
                const statuses = devices.get(dtoDevice.uid)!.status_history
                statuses.length = 0
                statuses.push(...dtoDevice.status_history)
            }
        }
        updateRecentDeviceStatus()
    }

    async function updateStatus(dto: StatusResponseDTO): Promise<boolean> {
        let onlyLatestStatus: boolean = true
        let timeDiffMillis: number = 0
        if (dto.devices.length === 0 || dto.devices[0].status_history.length === 0) {
            // The daemon sends a lagged subscriber an empty tick; this log makes a missed status
            // delivery visible.
            console.error("Device Statuses are empty, this shouldn't happen anymore.")
            return onlyLatestStatus
        }
        if (devices.size > 0) {
            const device: Device = devices.values().next().value!
            timeDiffMillis = Math.abs(
                new Date(device.status.timestamp).getTime() -
                    new Date(dto.devices[0].status_history[0].timestamp).getTime(),
            )
            // System sleep raises no event: a gap between status timestamps is the only signal.
            // Daemon reconnect and browser tab suspension trigger their own reloads.
            if (timeDiffMillis > reloadAfterTimeoutThreshold) {
                onlyLatestStatus = false
            }
        }

        if (onlyLatestStatus) {
            sortAllStatusHistory(dto)
            for (const dtoDevice of dto.devices) {
                if (devices.has(dtoDevice.uid)) {
                    const statuses = devices.get(dtoDevice.uid)!.status_history
                    statuses.push(...dtoDevice.status_history)
                    statuses.shift()
                }
            }
            updateRecentDeviceStatus()
        } else {
            const daemonState = useDaemonState()
            if (!daemonState.connected) {
                // The reconnect handler reloads the UI.
                console.info(
                    `[${new Date().toUTCString()}]:\nDevice Statuses are out of sync by ${new Intl.NumberFormat().format(
                        timeDiffMillis,
                    )}ms. Daemon was disconnected, full UI reload incoming.`,
                )
                return true
            }
            console.info(
                `[${new Date().toUTCString()}]:\nDevice Statuses are out of sync by ${new Intl.NumberFormat().format(
                    timeDiffMillis,
                )}ms, reloading all states and statuses.`,
            )
            // A full reload, not a status-only resync: a partial refresh broke graph array
            // order and other edge cases across the app. It is rare and fast.
            reloadUI()
        }
        return onlyLatestStatus
    }

    function sortAllStatusHistory(allStatusesDto: StatusResponseDTO) {
        const settingsStore = useSettingsStore()
        for (const dtoDevice of allStatusesDto.devices) {
            const menuOrderItem = settingsStore.menuOrder.find((item) => item.id === dtoDevice.uid)
            if (menuOrderItem?.children?.length) {
                const getIndex = (channelName: string) => {
                    const index = menuOrderItem.children.indexOf(`${dtoDevice.uid}_${channelName}`)
                    return index >= 0 ? index : Number.MAX_SAFE_INTEGER
                }
                dtoDevice.status_history.forEach((status) => {
                    status.channels.sort(
                        (a: ChannelStatus, b: ChannelStatus) => getIndex(a.name) - getIndex(b.name),
                    )
                    status.temps.sort(
                        (a: TempStatus, b: TempStatus) => getIndex(a.name) - getIndex(b.name),
                    )
                })
            }
        }
    }

    async function loadAmdGpuOverdrive(): Promise<void> {
        const status = await daemonClient.getAmdGpuOverdrive()
        if (status != null) applyAmdGpuOverdrive(status)
    }

    // A run that ends gets a toast that stays until dismissed: the user may have walked away
    // during a rebuild that took minutes.
    function applyAmdGpuOverdrive(status: AmdGpuOverdriveStatus): void {
        const previous = amdGpuOverdrive.value
        amdGpuOverdrive.value = status
        if (!overdriveEventIsOutcome(previous, status)) return
        const decision = overdriveOutcomeToast(status)
        if (decision != null) showAmdGpuOverdriveToast(decision)
    }

    function showAmdGpuOverdriveToast(decision: OverdriveToast): void {
        toast.add({
            severity: decision.severity,
            summary: t(decision.summaryKey),
            detail: decision.detail != null ? overdriveMessageText(decision.detail, t) : undefined,
            life: 0,
        })
    }

    /**
     * One connection for every event kind. Browsers cap concurrent connections per origin
     * over HTTP/1.1 (6 in Chrome, per profile rather than per tab), so one stream per event
     * kind starved the UI's own REST calls once a second tab was open.
     */
    async function updateFromSSE(): Promise<void> {
        const thisStore = useDeviceStore()
        const daemonState = useDaemonState()
        const settingsStore = useSettingsStore()

        async function handleStatus(data: string): Promise<void> {
            const dto = plainToInstance(StatusResponseDTO, JSON.parse(data) as object)
            await thisStore.updateStatus(dto)
            daemonState.noteStatusReceived()
            await daemonState.setConnected(true)
            chromeNetworkErrorCount = 0
        }

        async function handleLog(newLog: string): Promise<void> {
            logLines.value = appendLogChunk(logLines.value, newLog)
            const issueLevel = chunkIssueLevel(newLog)
            if (issueLevel === 'ERROR') {
                await daemonState.setStatus(DaemonStatus.ERROR)
            } else if (issueLevel === 'WARN') {
                if (daemonState.status !== DaemonStatus.ERROR) {
                    await daemonState.setStatus(DaemonStatus.WARN)
                }
            }
        }

        async function handleMode(data: string): Promise<void> {
            const modeMessage = plainToInstance(ModeActivated, JSON.parse(data) as object)
            settingsStore.modeActiveCurrent = modeMessage.uid
            settingsStore.modeActivePrevious = modeMessage.previous_uid
            await settingsStore.loadDaemonDeviceSettings() // need to reload all settings after applying mode
            emitter.emit('active-modes-change-menu')
        }

        let resyncAlertLogs: Array<AlertLog> = []

        function handleAlert(data: string): void {
            const alertMessage = plainToInstance(AlertLog, JSON.parse(data) as object)
            console.debug('Received Alert: ', alertMessage)
            // After a lag, the daemon sends the resync snapshot before the changes it kept, so
            // these repeat what the snapshot already applied. Applying one again would log and
            // toast it twice. Only snapshot logs count: a REST reload can land a live change's
            // log before its event, and that event must still toast.
            if (takeAlertLog(resyncAlertLogs, alertMessage)) return
            settingsStore.alertLogs.push(alertMessage)
            let foundAlert = settingsStore.alerts.find((alert) => alert.uid === alertMessage.uid)
            if (foundAlert) {
                foundAlert.state = alertMessage.state
            }
            settingsStore.clearAlertAttention(alertMessage.uid)
            if (alertMessage.state === AlertState.Active) {
                settingsStore.alertsActive.push(alertMessage.uid)
            } else if (alertMessage.state === AlertState.Error) {
                settingsStore.alertsError.push(alertMessage.uid)
            }
            toastAlertLog(alertMessage)
        }

        // Toasts every change this client had not seen, the dropped ones included, since the
        // kept changes that follow are skipped as repeats.
        function handleAlertsSnapshot(data: string): void {
            const snapshot = plainToInstance(AlertsDTO, JSON.parse(data) as object)
            const missed = unseenAlertLogs(settingsStore.alertLogs, snapshot.logs)
            resyncAlertLogs = [...snapshot.logs]
            settingsStore.applyAlertsSnapshot(snapshot)
            for (const log of missed) {
                toastAlertLog(log)
            }
        }

        function toastAlertLog(log: AlertLog): void {
            // Silenced and quiet changes still update state; only the toast is muted.
            const decision = alertToast(log)
            if (decision == null) return
            toast.add({
                severity: decision.severity,
                summary: t(decision.summaryKey),
                detail: `${log.name} - ${log.message}`,
                life: decision.life,
            })
        }

        async function handleEvent(eventName: string, data: string): Promise<void> {
            switch (eventName) {
                case 'status':
                    await handleStatus(data)
                    return
                // Device-health transitions arrive as one batch of deltas per subject per tick.
                case 'missing':
                    for (const delta of plainToInstance(
                        SourceDelta,
                        JSON.parse(data) as Array<object>,
                    )) {
                        settingsStore.applyMissingDelta(delta)
                    }
                    return
                case 'stale-source':
                    for (const delta of plainToInstance(
                        SourceDelta,
                        JSON.parse(data) as Array<object>,
                    )) {
                        settingsStore.applyStaleSourceDelta(delta)
                    }
                    return
                case 'failsafe':
                    for (const delta of plainToInstance(
                        FailsafeDelta,
                        JSON.parse(data) as Array<object>,
                    )) {
                        settingsStore.applyFailsafeDelta(delta)
                    }
                    return
                case 'unreachable':
                    for (const delta of plainToInstance(
                        UnreachableDelta,
                        JSON.parse(data) as Array<object>,
                    )) {
                        settingsStore.applyUnreachableDelta(delta)
                    }
                    return
                // Full-state resync the daemon sends when this client lagged the
                // health broadcast and missed transition batches.
                case 'health':
                    settingsStore.applyDeviceHealthSnapshot(
                        plainToInstance(DeviceHealthDTO, JSON.parse(data) as object),
                    )
                    return
                case 'log':
                    await handleLog(data)
                    return
                case 'mode':
                    await handleMode(data)
                    return
                case 'alert':
                    handleAlert(data)
                    return
                // Full-state resync the daemon sends when this client lagged the alert
                // broadcast and missed alert changes, which no later event repeats.
                case 'alerts':
                    handleAlertsSnapshot(data)
                    return
                case 'system':
                    settingsStore.applySystemEvent(
                        plainToInstance(SystemEventDTO, JSON.parse(data) as object),
                    )
                    return
                case 'amd-gpu-overdrive':
                    applyAmdGpuOverdrive(
                        plainToInstance(AmdGpuOverdriveStatus, JSON.parse(data) as object),
                    )
                    return
                case 'notification':
                    if (inPageNotificationsEnabled) showDesktopNotification(data)
                    return
                default:
                    // A kind from a newer daemon: ignore it rather than mis-handle it as a
                    // status tick.
                    console.debug(`Ignoring unknown SSE event: ${eventName}`)
            }
        }

        async function startSSE(): Promise<void> {
            await fetchEventSource(`${daemonClient.daemonURL}sse`, {
                credentials: 'include',
                async onopen(response) {
                    if (response.ok) return
                    if (response.status === 401) {
                        throw new Error('Unauthorized')
                    }
                    throw new Error(`SSE error: ${response.status}`)
                },
                async onmessage(event) {
                    if (event.data.length === 0) return // keep-alive message
                    await handleEvent(event.event, event.data)
                },
                async onclose() {
                    await daemonState.setConnected(false)
                    thisStore.loggedIn = false
                    chromeNetworkErrorCount = 0
                    await sleep(1000)
                    await startSSE()
                },
                // changing onerror to async causes spam retry loop
                // @ts-ignore
                onerror(err: any) {
                    if (
                        isChromeNetworkError(err) &&
                        chromeNetworkErrorCount < chromeNetworkErrorThreshold
                    ) {
                        // net::ERR_NETWORK_CHANGED: Chrome reads Docker network activity as a
                        // network change. https://issues.chromium.org/issues/41465264
                        console.warn('Chrome Network error. Retrying...')
                        chromeNetworkErrorCount++
                        return
                    }
                    if (err.message === 'Unauthorized') {
                        console.warn('SSE returned 401 - reloading for re-authentication.')
                        thisStore.handleSessionExpired()
                        throw err // stop retries
                    }
                    daemonState.setConnected(false)
                    thisStore.loggedIn = false
                    // auto-retry every second (return number to specify retry interval)
                },
            })
        }
        console.info('Listening for Daemon Events')
        return await startSSE()
    }

    async function initNotificationWorker(): Promise<void> {
        if (isQtApp()) {
            // The Qt app handles notifications via coolercontrold notify subprocess.
            return
        }
        if (!('Notification' in window)) {
            console.warn('Notification API not supported; browser notifications disabled.')
            return
        }
        const permission = await Notification.requestPermission()
        if (permission !== 'granted') {
            console.info('Notification permission denied by user.')
            return
        }
        // A service worker keeps notifications independent of the page. It is unavailable with
        // self-signed SSL, an insecure context, or no SW support, hence the in-page fallback.
        // It subscribes to notifications alone: the full stream would push a status tick
        // per second at it forever just to catch the occasional notification.
        const notificationsUrl = `${daemonClient.daemonURL}sse?events=notifications`
        if ('serviceWorker' in navigator) {
            try {
                const registration = await navigator.serviceWorker.register('/notification-sw.js')
                const sw = registration.active || registration.waiting || registration.installing
                if (sw && sw.state === 'activated') {
                    sw.postMessage({ type: 'start', url: notificationsUrl })
                } else if (sw) {
                    sw.addEventListener('statechange', function listener() {
                        if (sw.state === 'activated') {
                            sw.removeEventListener('statechange', listener)
                            sw.postMessage({ type: 'start', url: notificationsUrl })
                        }
                    })
                }
                console.info('Notification Service Worker registered.')
                return
            } catch (err) {
                console.warn('Service Worker registration failed, using in-page fallback:', err)
            }
        }
        inPageNotificationsEnabled = true
        console.info('Handling notifications in-page.')
    }

    const NOTIFICATION_ICON_MAP: Record<string, string> = {
        triggered: '/icons/alert-triggered.png',
        resolved: '/icons/alert-resolved.png',
        error: '/icons/alert-error.png',
        info: '/icons/information.png',
        shutdown: '/icons/shutdown.png',
    }

    function showDesktopNotification(data: string): void {
        try {
            const notification = JSON.parse(data)
            new Notification(notification.title || 'CoolerControl', {
                body: notification.body || '',
                icon: NOTIFICATION_ICON_MAP[notification.icon] || NOTIFICATION_ICON_MAP['info'],
                silent: !notification.audio,
                requireInteraction: notification.urgency >= 2,
            })
        } catch (_) {
            // Ignore malformed messages.
        }
    }

    function updateRecentDeviceStatus(): void {
        for (const [uid, device] of devices) {
            if (!currentDeviceStatus.value.has(uid)) {
                currentDeviceStatus.value.set(uid, new Map<string, ChannelValues>())
            }
            let deviceStatuses = currentDeviceStatus.value.get(uid)!
            for (const temp of device.status.temps) {
                if (deviceStatuses.has(temp.name)) {
                    deviceStatuses.get(temp.name)!.temp = temp.temp.toFixed(1)
                } else {
                    deviceStatuses.set(temp.name, { temp: temp.temp.toFixed(1) })
                }
            }
            for (const channel of device.status.channels) {
                if (deviceStatuses.has(channel.name)) {
                    deviceStatuses.get(channel.name)!.duty = channel.duty?.toFixed(0)
                    deviceStatuses.get(channel.name)!.rpm = channel.rpm?.toFixed(0)
                    deviceStatuses.get(channel.name)!.freq = channel.freq?.toFixed(0)
                    deviceStatuses.get(channel.name)!.watts = channel.watts?.toFixed(1)
                } else {
                    deviceStatuses.set(channel.name, {
                        duty: channel.duty?.toFixed(0),
                        rpm: channel.rpm?.toFixed(0),
                        freq: channel.freq?.toFixed(0),
                        watts: channel.watts?.toFixed(1),
                    })
                }
            }
        }
        triggerRef(currentDeviceStatus)
    }

    document.addEventListener('visibilitychange', () => {
        if (document.hidden) {
            appHiddenTimestamp = Date.now()
        } else {
            // A brief hide does not suspend the app, so only a long one needs a reload.
            appShownTimestamp = Date.now()
            const hiddenMs = appShownTimestamp - appHiddenTimestamp
            if (hiddenMs > reloadAfterShownThreshold) {
                console.info(`App resumed after ${hiddenMs}ms, reloading UI`)
                reloadUI()
            }
        }
    })

    console.debug(`Device Store created`)
    return {
        daemonClient,
        allDevices,
        sleep,
        waitAndReload,
        reloadUI,
        toTitleCase,
        getDaemonAddress,
        setDaemonAddress,
        clearDaemonAddress,
        getDaemonPort,
        setDaemonPort,
        clearDaemonPort,
        getDaemonSslEnabled,
        setDaemonSslEnabled,
        clearDaemonSslEnabled,
        handshake,
        login,
        logout,
        handleSessionExpired,
        health,
        logLines,
        amdGpuOverdrive,
        loadAmdGpuOverdrive,
        applyAmdGpuOverdrive,
        showAmdGpuOverdriveToast,
        acknowledgeIssues,
        loadLogs,
        setPasswd,
        manageTokens,
        showConfigBackups,
        initializeDevices,
        loggedIn,
        isDefaultPasswd,
        accessDenied,
        accessDeniedReason,
        updateStatus,
        updateFromSSE,
        initNotificationWorker,
        currentDeviceStatus,
        round,
        sanitizeString,
        getREMSize,
        getFontFamily,
        getNumericFontFamily,
        isQtApp,
        isSafariWebKit,
        connectToQtIPC,
        reSortDevicesByMenuOrder,
        plugins,
        pluginUiInfo,
        loadAllPlugins,
    }
})
