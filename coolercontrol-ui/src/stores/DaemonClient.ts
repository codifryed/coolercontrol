// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import {
    AmdGpuOverdrivePlan,
    AmdGpuOverdriveStatus,
    type OverdriveAction,
} from '@/models/AmdGpuOverdrive.ts'
import axios, { type AxiosInstance, type AxiosResponse } from 'axios'
import axiosRetry, { isNetworkError } from 'axios-retry'
import { instanceToPlain, plainToInstance } from 'class-transformer'
import { DeviceResponseDTO, StatusResponseDTO } from '@/stores/DataTransferModels'
import { defaultStatsResponse, type StatsResponseDTO } from '@/models/Stats'
import type { ChannelAttribute, ChannelAttributesResponse } from '@/models/ChannelAttributes'
import { UISettingsDTO } from '@/models/UISettings'
import type { NameOverrides } from '@/models/NameOverrides'
import type { UID } from '@/models/Device'
import {
    DeviceSettingsReadDTO,
    DeviceSettingWriteLcdDTO,
    DeviceSettingWriteLightingDTO,
    DeviceSettingWriteManualDTO,
    DeviceSettingWriteProfileDTO,
    DeviceSettingWritePWMModeDTO,
} from '@/models/DaemonSettings'
import { Function, FunctionsDTO, Profile, ProfilesDTO } from '@/models/Profile'
import { GenerateProfilesRequest, GenerateProfilesResponse } from '@/models/ProfileGeneration'
import { ErrorResponse } from '@/models/ErrorResponse'
import {
    CoolerControlAllDeviceSettingsDTO,
    CoolerControlDeviceSettingsDTO,
    CoolerControlSettingsDTO,
} from '@/models/CCSettings'
import { CustomSensor } from '@/models/CustomSensor'
import {
    ActiveModeDTO,
    CreateModeDTO,
    Mode,
    ModeOrderDTO,
    ModesDTO,
    UpdateModeDTO,
} from '@/models/Mode'
import defaultHealthCheck, { HealthCheck } from '@/models/HealthCheck.ts'
import { Alert, AlertsDTO } from '@/models/Alert.ts'
import { PowerProfileModesDTO, PowerProfileStateDTO } from '@/models/PowerProfile.ts'
import { DetectionDTO, DeviceHealthDTO } from '@/models/DeviceHealth.ts'
import type {
    Calibration,
    CalibrationBatchStatus,
    CalibrationEntry,
    CalibrationStatus,
} from '@/models/Calibration.ts'
// @ts-ignore
import { AbortSignal } from 'abortcontroller-polyfill/dist/abortsignal-ponyfill'
import PluginsDto, { HasUiDto, PluginStatusDto } from '@/models/Plugins.ts'
import type {
    AccessTokenInfo,
    CreateTokenRequest,
    CreateTokenResponse,
} from '@/models/AccessToken.ts'
import type { BackupInfo, BackupList } from '@/models/Backup.ts'

export default class DaemonClient {
    public readonly daemonURL: string
    // A healthy daemon never takes this long; past it, assume it is not present.
    private daemonTimeout: number = 10_000
    // Image processing and mode activation run longer, and a login timing out under startup
    // load would raise a needless password prompt.
    private daemonTimeoutExtended: number = 15_000
    private daemonInitialConnectionTimeout: number = 20_000 // to allow extra time for the daemon to come up
    private daemonCompleteHistoryTimeout: number = 30_000 // takes a long time on a slow connection
    private killClientTimeout: number = 11_000
    private killClientTimeoutExtended: number = 16_000
    private responseLogging: boolean = false
    private readonly userId: string = 'CCAdmin'
    public readonly defaultPasswd: string = 'coolAdmin'
    private unauthorizedCallback: (error: any) => Promise<void> = async (
        _error: any,
    ): Promise<void> => {}
    private changedOnDiskCallback: () => void = (): void => {}

    constructor(daemonAddress: string, daemonPort: number, sslEnabled: boolean) {
        const prefix = sslEnabled ? 'https' : 'http'
        this.daemonURL = `${prefix}://${daemonAddress}:${daemonPort}/`
    }

    // A new instance per call: a long-lived one holds on to its responses and
    // they are never released for GC.
    private getClient(): AxiosInstance {
        const client = axios.create({
            baseURL: this.daemonURL,
            timeout: this.daemonTimeout,
            signal: AbortSignal.timeout(this.killClientTimeout),
            withCredentials: true,
            responseType: 'json',
            transitional: {
                // Throw SyntaxError on bad JSON; only works with responseType 'json'.
                silentJSONParsing: false,
                clarifyTimeoutError: true,
            },
        })
        this.addRetry(client)
        client.interceptors.response.use(undefined, (error: any) => {
            // The daemon refused a save because the file changed on disk since it read
            // it. Every save can meet this, so it is told here rather than per call.
            if (error?.response?.status === 412) this.changedOnDiskCallback()
            return Promise.reject(error)
        })
        return client
    }

    private addRetry(client: AxiosInstance): void {
        axiosRetry(client, {
            retries: 2,
            shouldResetTimeout: false,
            retryDelay: axiosRetry.exponentialDelay,
            retryCondition: async (error: any): Promise<boolean> => {
                if (
                    error.response &&
                    (error.response.status === 401 || error.response.status === 403) &&
                    !this.isAuthEndpoint(error.config?.url)
                ) {
                    await this.unauthorizedCallback(error)
                }
                return isNetworkError(error)
            },
            onRetry: (retryCount): void => {
                console.error('Error communicating with CoolerControl Daemon. Retry #' + retryCount)
            },
        })
    }

    // Endpoints whose 401 is expected during normal flows: verify-session
    // returns 401 when no session cookie exists yet (first load), and login
    // returns 401 on a wrong password. Treating either as a session-expired
    // event would trigger reloadUI in a tight loop and rate-limit the daemon.
    private isAuthEndpoint(url: string | undefined): boolean {
        if (url == null) return false
        return url.endsWith('/login') || url.endsWith('/verify-session')
    }

    private logError(err: any): void {
        console.warn(`[${new Date().toUTCString()}]\nCommunication Error: ${err}`)
    }

    private logDaemonResponse(response: AxiosResponse, name: string = 'Generic'): void {
        if (this.responseLogging) {
            console.debug(
                `[${new Date().toUTCString()}]\n${name} Response: ${
                    response.status
                } ${JSON.stringify(response.data)}`,
            )
        }
    }

    setUnauthorizedCallback(callback: (error: any) => Promise<void>): void {
        this.unauthorizedCallback = callback
    }

    setChangedOnDiskCallback(callback: () => void): void {
        this.changedOnDiskCallback = callback
    }

    /** Set by the handshake, so it is known before login. */
    safeMode: boolean = false
    /** The daemon found the UI settings file invalid, so nothing is saved to it. */
    uiSettingsInvalid: boolean = false

    async handshake(quick: boolean = false): Promise<boolean> {
        try {
            // The first connection attempt works harder; a quick one is a single short
            // try, for a caller that polls.
            const timeout = quick ? 2_000 : this.daemonInitialConnectionTimeout
            const response = await this.getClient().get('/handshake', {
                timeout: timeout,
                signal: AbortSignal.timeout(timeout),
                'axios-retry': {
                    retries: quick ? 0 : 8,
                },
            })
            this.logDaemonResponse(response, 'Handshake')
            const handshake: {
                shake: boolean
                safe_mode?: boolean
            } = response.data
            // Absent on a daemon from before safe mode existed.
            this.safeMode = handshake.safe_mode === true
            return handshake.shake
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async health(): Promise<HealthCheck> {
        try {
            const response = await this.getClient().get('/health', {
                'axios-retry': {
                    retries: 1,
                },
            })
            this.logDaemonResponse(response, 'Health')
            // Absent on a daemon from before safe mode existed.
            response.data.details.safe_mode ??= false
            response.data.details.config_problems ??= []
            return response.data
        } catch (err) {
            this.logError(err)
            return defaultHealthCheck()
        }
    }

    async logs(): Promise<string> {
        try {
            const response = await this.getClient().get('/logs', {
                responseType: 'text',
                'axios-retry': {
                    retries: 1,
                },
            })
            return response.data
        } catch (err) {
            this.logError(err)
            return ''
        }
    }

    async acknowledgeIssues(): Promise<void> {
        try {
            const response = await this.getClient().post(
                '/acknowledge',
                {},
                {
                    'axios-retry': {
                        retries: 1,
                    },
                },
            )
            this.logDaemonResponse(response, 'Acknowledge Issues')
        } catch (err) {
            this.logError(err)
        }
    }

    async login(passwd: string | undefined = undefined): Promise<true | ErrorResponse> {
        if (passwd == null || passwd.length === 0) {
            passwd = this.defaultPasswd
        }
        try {
            const response = await this.getClient().post(
                '/login',
                {},
                {
                    timeout: this.daemonTimeoutExtended,
                    signal: AbortSignal.timeout(this.killClientTimeoutExtended),
                    auth: {
                        username: this.userId,
                        password: passwd,
                    },
                    'axios-retry': {
                        retries: 0,
                    },
                },
            )
            this.logDaemonResponse(response, 'Login')
            return true
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    async sessionIsValid(): Promise<boolean> {
        try {
            const response = await this.getClient().post(
                '/verify-session',
                {},
                {
                    'axios-retry': {
                        retries: 0,
                    },
                },
            )
            this.logDaemonResponse(response, 'Session Check')
            return true
        } catch (err: any) {
            this.logError(err)
            return false
        }
    }

    async setPasswd(currentPasswd: string, newPasswd: string): Promise<undefined | ErrorResponse> {
        if (newPasswd.length === 0) {
            return new ErrorResponse('Password cannot be empty')
        }
        try {
            const response = await this.getClient().post(
                '/set-passwd',
                { current_password: currentPasswd },
                {
                    auth: {
                        username: this.userId,
                        password: newPasswd,
                    },
                    'axios-retry': {
                        retries: 0,
                    },
                },
            )
            this.logDaemonResponse(response, 'Set Password')
            return undefined
        } catch (err: any) {
            this.logError(err)
            return err.response
                ? plainToInstance(ErrorResponse, err.response.data as object)
                : new ErrorResponse('Unknown Cause')
        }
    }

    async logout(): Promise<void> {
        try {
            const response = await this.getClient().post(
                '/logout',
                {},
                {
                    'axios-retry': {
                        retries: 0,
                    },
                },
            )
            this.logDaemonResponse(response, 'Logout')
        } catch (err: any) {
            this.logError(err)
        }
    }

    async requestDevices(): Promise<DeviceResponseDTO> {
        try {
            const response = await this.getClient().get('/devices')
            this.logDaemonResponse(response, 'Devices')
            return plainToInstance(DeviceResponseDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return new DeviceResponseDTO()
        }
    }

    async completeStatusHistory(): Promise<StatusResponseDTO> {
        try {
            const response = await this.getClient().post(
                '/status',
                { all: true },
                {
                    timeout: this.daemonCompleteHistoryTimeout,
                    signal: AbortSignal.timeout(this.daemonCompleteHistoryTimeout),
                },
            )
            this.logDaemonResponse(response, 'All Statuses')
            return plainToInstance(StatusResponseDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            console.info('This can happen when the tab goes into an inactive state.')
            return new StatusResponseDTO([])
        }
    }

    async recentStatus(): Promise<StatusResponseDTO> {
        try {
            const response = await this.getClient().post('/status', {})
            this.logDaemonResponse(response, 'Single Status')
            return plainToInstance(StatusResponseDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            console.info(
                'This can happen when the tab goes into an inactive state and should be re-synced once active again.',
            )
            return new StatusResponseDTO([])
        }
    }

    /** Empty on failure so callers can render a sane baseline. */
    async getStats(): Promise<StatsResponseDTO> {
        try {
            const response = await this.getClient().get('/stats')
            this.logDaemonResponse(response, 'Stats')
            return response.data as StatsResponseDTO
        } catch (err) {
            this.logError(err)
            return defaultStatsResponse()
        }
    }

    /** Empty on failure, including daemons older than the endpoint. */
    async getChannelAttributes(
        deviceUID: UID,
        channelName: string,
    ): Promise<Array<ChannelAttribute>> {
        try {
            const response = await this.getClient().get(
                `/devices/${deviceUID}/channels/${channelName}/attributes`,
            )
            this.logDaemonResponse(response, 'Channel Attributes')
            return (response.data as ChannelAttributesResponse).attributes ?? []
        } catch (err) {
            this.logError(err)
            return []
        }
    }

    /** The returned baseline is count=1, min=max=avg=latest value per channel. */
    async resetStats(): Promise<StatsResponseDTO> {
        try {
            const response = await this.getClient().delete('/stats')
            this.logDaemonResponse(response, 'Reset Stats')
            return response.data as StatsResponseDTO
        } catch (err) {
            this.logError(err)
            return defaultStatsResponse()
        }
    }

    async saveUISettings(uiSettings: UISettingsDTO): Promise<boolean> {
        try {
            const response = await this.getClient().put('/settings/ui', instanceToPlain(uiSettings))
            this.logDaemonResponse(response, 'Save UI Settings')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async loadUISettings(): Promise<UISettingsDTO> {
        try {
            const response = await this.getClient().get('/settings/ui')
            this.logDaemonResponse(response, 'Load UI Settings')
            if ((response.data as string).length == 0) {
                return new UISettingsDTO()
            }
            return plainToInstance(UISettingsDTO, response.data as object)
        } catch (err: any) {
            this.logError(err)
            // The file exists but is invalid. The UI runs on defaults and must not
            // save over it; a missing file is an empty 200 instead.
            if (err.response?.status === 503) this.uiSettingsInvalid = true
            return new UISettingsDTO()
        }
    }

    async loadNameOverrides(): Promise<NameOverrides> {
        try {
            const response = await this.getClient().get('/settings/overrides')
            this.logDaemonResponse(response, 'Load Name Overrides')
            return response.data as NameOverrides
        } catch (err) {
            this.logError(err)
            return { devices: {} }
        }
    }

    /** `null` removes the override. */
    async saveDeviceNameOverride(
        deviceUID: UID,
        name: string | null,
    ): Promise<true | ErrorResponse> {
        try {
            const response = await this.getClient().put(
                `/settings/devices/${deviceUID}/overrides`,
                { name: name },
            )
            this.logDaemonResponse(response, 'Save Device Name Override')
            return true
        } catch (err: any) {
            this.logError(err)
            if (err.response?.data) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    /** `null` removes the override. */
    async saveChannelLabelOverride(
        deviceUID: UID,
        channelName: string,
        label: string | null,
    ): Promise<true | ErrorResponse> {
        try {
            const response = await this.getClient().put(
                `/settings/devices/${deviceUID}/channels/${channelName}/overrides`,
                { label: label },
            )
            this.logDaemonResponse(response, 'Save Channel Label Override')
            return true
        } catch (err: any) {
            this.logError(err)
            if (err.response?.data) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    async loadCCSettings(): Promise<CoolerControlSettingsDTO> {
        try {
            const response = await this.getClient().get('/settings')
            this.logDaemonResponse(response, 'Load CC Settings')
            return plainToInstance(CoolerControlSettingsDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return new CoolerControlSettingsDTO()
        }
    }

    async saveCCSettings(ccSettings: CoolerControlSettingsDTO): Promise<boolean> {
        try {
            const response = await this.getClient().patch('/settings', instanceToPlain(ccSettings))
            this.logDaemonResponse(response, 'Save CC Settings')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    /** Undefined means the request failed, not that the daemon offers no profiles. */
    async getPowerProfiles(): Promise<PowerProfileStateDTO | undefined> {
        try {
            const response = await this.getClient().get('/power-profiles')
            this.logDaemonResponse(response, 'Get Power Profiles')
            return plainToInstance(PowerProfileStateDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return undefined
        }
    }

    /** Every referenced Mode must exist. */
    async savePowerProfileModes(dto: PowerProfileModesDTO): Promise<boolean> {
        try {
            const response = await this.getClient().put(
                '/power-profiles/modes',
                instanceToPlain(dto),
            )
            this.logDaemonResponse(response, 'Save Power Profile Modes')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async loadCCAllDeviceSettings(): Promise<CoolerControlAllDeviceSettingsDTO> {
        try {
            const response = await this.getClient().get('/settings/devices')
            this.logDaemonResponse(response, 'Load CC Settings for All devices')
            return plainToInstance(CoolerControlAllDeviceSettingsDTO, response.data as object)
        } catch (err: any) {
            this.logError(err)
            return new CoolerControlAllDeviceSettingsDTO()
        }
    }

    async loadCCDeviceSettings(
        deviceUID: UID,
        device_name: string,
    ): Promise<CoolerControlDeviceSettingsDTO> {
        try {
            const response = await this.getClient().get(`/settings/devices/${deviceUID}`)
            this.logDaemonResponse(response, 'Load CC Settings for a device')
            return plainToInstance(CoolerControlDeviceSettingsDTO, response.data as object)
        } catch (err: any) {
            this.logError(err)
            return new CoolerControlDeviceSettingsDTO(deviceUID, device_name)
        }
    }

    /**
     * The error carries the daemon's message, e.g. when a disable would orphan a
     * Profile temp source or a Custom Sensor source.
     */
    async saveCCDeviceSettings(
        deviceUID: UID,
        ccDeviceSettings: CoolerControlDeviceSettingsDTO,
    ): Promise<true | ErrorResponse> {
        try {
            const response = await this.getClient().put(
                `/settings/devices/${deviceUID}`,
                instanceToPlain(ccDeviceSettings),
            )
            this.logDaemonResponse(response, 'Save CC Settings for a device')
            return true
        } catch (err: any) {
            this.logError(err)
            if (err.response?.data) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    async loadDeviceSettings(deviceUID: UID): Promise<DeviceSettingsReadDTO> {
        try {
            const response = await this.getClient().get(`/devices/${deviceUID}/settings`)
            this.logDaemonResponse(response, 'Load Device Settings')
            return plainToInstance(DeviceSettingsReadDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return new DeviceSettingsReadDTO()
        }
    }

    async saveDeviceSettingManual(
        deviceUID: UID,
        channelName: string,
        setting: DeviceSettingWriteManualDTO,
    ): Promise<boolean> {
        try {
            const response = await this.getClient().put(
                `/devices/${deviceUID}/settings/${channelName}/manual`,
                instanceToPlain(setting),
            )
            this.logDaemonResponse(response, 'Apply Device Setting Manual')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async saveDeviceSettingProfile(
        deviceUID: UID,
        channelName: string,
        setting: DeviceSettingWriteProfileDTO,
    ): Promise<boolean> {
        try {
            const response = await this.getClient().put(
                `/devices/${deviceUID}/settings/${channelName}/profile`,
                instanceToPlain(setting),
            )
            this.logDaemonResponse(response, 'Apply Device Setting Profile')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async saveDeviceSettingLcd(
        deviceUID: UID,
        channelName: string,
        setting: DeviceSettingWriteLcdDTO,
    ): Promise<boolean> {
        try {
            const response = await this.getClient().put(
                `/devices/${deviceUID}/settings/${channelName}/lcd`,
                instanceToPlain(setting),
                {
                    timeout: this.daemonTimeoutExtended,
                    signal: AbortSignal.timeout(this.killClientTimeoutExtended),
                },
            )
            this.logDaemonResponse(response, 'Apply Device Setting LCD')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async getDeviceSettingLcdImage(
        deviceUID: UID,
        channelName: string,
    ): Promise<File | ErrorResponse> {
        try {
            const response = await this.getClient().get(
                `/devices/${deviceUID}/settings/${channelName}/lcd/images`,
                { responseType: 'arraybuffer' },
            )
            this.logDaemonResponse(response, 'Get LCD Image Files')
            const isGif = response.headers['content-type'] === 'image/gif'
            const fileExt = isGif ? 'gif' : 'png'
            const contentType = isGif ? 'image/gif' : 'image/png'
            return new File(
                [new Blob([response.data], { type: contentType })],
                `lcd_image.${fileExt}`,
                { type: contentType },
            )
        } catch (err: any) {
            this.logError(err)
            if (err.response != null && err.response.data != null) {
                // Axios cannot pick a response type per outcome, so the error body is an
                // arraybuffer too: https://github.com/axios/axios/issues/2434
                const decoder = new TextDecoder('utf-8')
                return plainToInstance(
                    ErrorResponse,
                    JSON.parse(decoder.decode(err.response.data)) as object,
                )
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async saveDeviceSettingLcdImages(
        deviceUID: UID,
        channelName: string,
        setting: DeviceSettingWriteLcdDTO,
        files: Array<File>,
    ): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().putForm(
                `/devices/${deviceUID}/settings/${channelName}/lcd/images`,
                {
                    mode: setting.mode,
                    brightness: setting.brightness,
                    orientation: setting.orientation,
                    'images[]': files,
                },
                {
                    timeout: this.daemonTimeoutExtended,
                    signal: AbortSignal.timeout(this.killClientTimeoutExtended),
                },
            )
            this.logDaemonResponse(response, 'Apply LCD Image Files')
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async processLcdImageFiles(
        deviceUID: UID,
        channelName: string,
        files: Array<File>,
    ): Promise<File | ErrorResponse> {
        try {
            const response = await this.getClient().postForm(
                `/devices/${deviceUID}/settings/${channelName}/lcd/images`,
                {
                    mode: 'image',
                    'images[]': files,
                },
                {
                    timeout: this.daemonCompleteHistoryTimeout,
                    signal: AbortSignal.timeout(this.daemonCompleteHistoryTimeout),
                    responseType: 'arraybuffer',
                },
            )
            this.logDaemonResponse(response, 'Process Image Files')
            const isGif = response.headers['content-type'] === 'image/gif'
            const fileExt = isGif ? 'gif' : 'png'
            const contentType = isGif ? 'image/gif' : 'image/png'
            return new File(
                [new Blob([response.data], { type: contentType })],
                `lcd_image.${fileExt}`,
                { type: contentType },
            )
        } catch (err: any) {
            this.logError(err)
            if (err.response != null && err.response.data != null) {
                // Axios cannot pick a response type per outcome, so the error body is an
                // arraybuffer too: https://github.com/axios/axios/issues/2434
                const decoder = new TextDecoder('utf-8')
                return plainToInstance(
                    ErrorResponse,
                    JSON.parse(decoder.decode(err.response.data)) as object,
                )
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async saveDeviceSettingLighting(
        deviceUID: UID,
        channelName: string,
        setting: DeviceSettingWriteLightingDTO,
    ): Promise<boolean> {
        try {
            const response = await this.getClient().put(
                `/devices/${deviceUID}/settings/${channelName}/lighting`,
                instanceToPlain(setting),
            )
            this.logDaemonResponse(response, 'Apply Device Setting Lighting')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async saveDeviceSettingPWM(
        deviceUID: UID,
        channelName: string,
        setting: DeviceSettingWritePWMModeDTO,
    ): Promise<boolean> {
        try {
            const response = await this.getClient().put(
                `/devices/${deviceUID}/settings/${channelName}/pwm`,
                instanceToPlain(setting),
            )
            this.logDaemonResponse(response, 'Apply Device Setting PWM Mode')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async saveDeviceSettingReset(deviceUID: UID, channelName: string): Promise<boolean> {
        try {
            const response = await this.getClient().put(
                `/devices/${deviceUID}/settings/${channelName}/reset`,
            )
            this.logDaemonResponse(response, 'Apply Device Setting RESET')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async loadFunctions(): Promise<FunctionsDTO> {
        try {
            const response = await this.getClient().get('/functions')
            this.logDaemonResponse(response, 'Load Functions')
            return plainToInstance(FunctionsDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return new FunctionsDTO()
        }
    }

    async saveFunctionsOrder(functions: FunctionsDTO): Promise<boolean> {
        try {
            const response = await this.getClient().post(
                '/functions/order',
                instanceToPlain(functions),
            )
            this.logDaemonResponse(response, 'Save Functions Order')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async saveFunction(fun: Function): Promise<boolean> {
        try {
            const response = await this.getClient().post('/functions', instanceToPlain(fun))
            this.logDaemonResponse(response, 'Save Function')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async updateFunction(fun: Function): Promise<boolean> {
        try {
            const response = await this.getClient().put('/functions', instanceToPlain(fun))
            this.logDaemonResponse(response, 'Update Function')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    /** The daemon also updates any settings that used it. */
    async deleteFunction(functionsUID: UID): Promise<boolean> {
        try {
            const response = await this.getClient().delete(`/functions/${functionsUID}`)
            this.logDaemonResponse(response, 'Delete Function')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async loadProfiles(): Promise<ProfilesDTO> {
        try {
            const response = await this.getClient().get('/profiles')
            this.logDaemonResponse(response, 'Load Profiles')
            return plainToInstance(ProfilesDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return new ProfilesDTO()
        }
    }

    async saveProfilesOrder(profiles: ProfilesDTO): Promise<boolean> {
        try {
            const response = await this.getClient().post(
                '/profiles/order',
                instanceToPlain(profiles),
            )
            this.logDaemonResponse(response, 'Save Profiles Order')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async saveProfile(profile: Profile): Promise<boolean> {
        try {
            const response = await this.getClient().post('/profiles', instanceToPlain(profile))
            this.logDaemonResponse(response, 'Save Profile')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    async updateProfile(profile: Profile): Promise<boolean> {
        try {
            const response = await this.getClient().put('/profiles', instanceToPlain(profile))
            this.logDaemonResponse(response, 'Update Profile')
            return true
        } catch (err) {
            this.logError(err)
            return false
        }
    }

    /**
     * Nothing is persisted: the user previews the proposal and confirms before the
     * normal save endpoints persist it.
     */
    async generateProfiles(
        request: GenerateProfilesRequest,
    ): Promise<GenerateProfilesResponse | undefined> {
        try {
            const response = await this.getClient().post(
                '/profiles/generate',
                instanceToPlain(request),
            )
            this.logDaemonResponse(response, 'Generate Profiles')
            return plainToInstance(GenerateProfilesResponse, response.data as object)
        } catch (err) {
            this.logError(err)
            return undefined
        }
    }

    /** The daemon also updates any settings that used it. */
    async deleteProfile(profileUID: UID): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().delete(`/profiles/${profileUID}`)
            this.logDaemonResponse(response, 'Delete Profile')
            return
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async getModes(): Promise<ModesDTO> {
        try {
            const response = await this.getClient().get('/modes')
            this.logDaemonResponse(response, 'Get Modes')
            return plainToInstance(ModesDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return new ModesDTO()
        }
    }

    async saveModesOrder(modeOrderDto: ModeOrderDTO): Promise<void> {
        try {
            const response = await this.getClient().post(
                '/modes/order',
                instanceToPlain(modeOrderDto),
            )
            this.logDaemonResponse(response, 'Set Modes Order')
        } catch (err) {
            this.logError(err)
        }
    }

    async createMode(createModeDto: CreateModeDTO): Promise<Mode | ErrorResponse> {
        try {
            const response = await this.getClient().post('/modes', instanceToPlain(createModeDto))
            this.logDaemonResponse(response, 'Save Mode')
            return plainToInstance(Mode, response.data as object)
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async duplicateMode(modeUID: UID): Promise<Mode | ErrorResponse> {
        try {
            const response = await this.getClient().post(`/modes/${modeUID}/duplicate`)
            this.logDaemonResponse(response, 'Duplicate Mode')
            return plainToInstance(Mode, response.data as object)
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async updateMode(updateModeDto: UpdateModeDTO): Promise<void | ErrorResponse> {
        try {
            const response = await this.getClient().put('/modes', instanceToPlain(updateModeDto))
            this.logDaemonResponse(response, 'Update Mode')
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async updateModeSettings(modeUID: UID): Promise<Mode | ErrorResponse> {
        try {
            const response = await this.getClient().put(`/modes/${modeUID}/settings`)
            this.logDaemonResponse(response, 'Update Mode Settings')
            return plainToInstance(Mode, response.data as object)
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async deleteMode(modeUID: UID): Promise<void | ErrorResponse> {
        try {
            const response = await this.getClient().delete(`/modes/${modeUID}`)
            this.logDaemonResponse(response, 'Delete Mode')
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async getActiveModeUIDs(): Promise<ActiveModeDTO> {
        try {
            const response = await this.getClient().get('/modes-active')
            this.logDaemonResponse(response, 'Get Active Mode')
            return plainToInstance(ActiveModeDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return new ActiveModeDTO()
        }
    }

    async activateMode(modeUID: UID): Promise<void | ErrorResponse> {
        try {
            const response = await this.getClient().post(
                `/modes-active/${modeUID}`,
                {},
                {
                    // more time is needed for various device settings to be applied
                    timeout: this.daemonTimeoutExtended,
                    signal: AbortSignal.timeout(this.killClientTimeoutExtended),
                },
            )
            this.logDaemonResponse(response, 'Activate Mode')
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async getCustomSensors(): Promise<Array<CustomSensor>> {
        try {
            const response = await this.getClient().get('/custom-sensors')
            this.logDaemonResponse(response, 'Get Custom Sensors')
            if (response.data.custom_sensors == null) {
                throw new Error('custom_sensors is not present')
            }
            return (response.data.custom_sensors as Array<object>).map((sensor) =>
                plainToInstance(CustomSensor, sensor),
            )
        } catch (err) {
            this.logError(err)
            return []
        }
    }

    async getCustomSensor(customSensorID: string): Promise<CustomSensor | ErrorResponse> {
        try {
            const response = await this.getClient().get(`/custom-sensors/${customSensorID}`)
            this.logDaemonResponse(response, 'Get Custom Sensor')
            return plainToInstance(CustomSensor, response.data as object)
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async saveCustomSensor(sensor: CustomSensor): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().post('/custom-sensors', instanceToPlain(sensor))
            this.logDaemonResponse(response, 'Save Custom Sensor')
            return
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async updateCustomSensor(sensor: CustomSensor): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().put('/custom-sensors', instanceToPlain(sensor))
            this.logDaemonResponse(response, 'Update Custom Sensor')
            return
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async deleteCustomSensor(customSensorID: string): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().delete(`/custom-sensors/${customSensorID}`)
            this.logDaemonResponse(response, 'Delete Custom Sensor')
            return
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async loadDeviceHealth(): Promise<DeviceHealthDTO> {
        try {
            const response = await this.getClient().get('/devices/health')
            this.logDaemonResponse(response, 'Load Device Health')
            return plainToInstance(DeviceHealthDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return new DeviceHealthDTO()
        }
    }

    /**
     * What the startup Super-I/O probe found. Deliberately does not trigger a
     * fresh probe: startup is when module loading happens, so it is the run
     * that explains an unbound chip.
     */
    async loadDetection(): Promise<DetectionDTO> {
        try {
            const response = await this.getClient().get('/detect')
            this.logDaemonResponse(response, 'Load Detection')
            return plainToInstance(DetectionDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return new DetectionDTO()
        }
    }

    /**
     * Generated by the daemon, the only thing that can enumerate liquidctl
     * devices safely. The compact default is trimmed to stay pasteable.
     */
    async loadHardwareReport(full: boolean): Promise<string> {
        try {
            // The full tree walks every hwmon device, and a `pwmN` read on a USB
            // device such as an Aquacomputer Octo costs 200-400ms per channel, so
            // a machine with a few of them legitimately needs well past the
            // default 10s. Kept at the daemon's own request timeout so whatever
            // it produces, report or failure, is what the user is shown.
            const response = await this.getClient().get('/hardware-report', {
                params: { full },
                timeout: this.daemonCompleteHistoryTimeout,
                signal: AbortSignal.timeout(this.daemonCompleteHistoryTimeout),
            })
            this.logDaemonResponse(response, 'Load Hardware Report')
            return (response.data as { report: string }).report
        } catch (err) {
            this.logError(err)
            return ''
        }
    }

    async loadAlertsAndLogs(): Promise<AlertsDTO> {
        try {
            const response = await this.getClient().get('/alerts')
            this.logDaemonResponse(response, 'Load Alerts')
            return plainToInstance(AlertsDTO, response.data as object)
        } catch (err) {
            this.logError(err)
            return new AlertsDTO()
        }
    }

    async createAlert(alert: Alert): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().post('/alerts', instanceToPlain(alert))
            this.logDaemonResponse(response, 'Create Alert')
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async updateAlert(alert: Alert): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().put('/alerts', instanceToPlain(alert))
            this.logDaemonResponse(response, 'Update Alert')
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async deleteAlert(alertUID: UID): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().delete(`/alerts/${alertUID}`)
            this.logDaemonResponse(response, 'Delete Alert')
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async setFanControlToggle(deviceUID: UID, enable: boolean): Promise<undefined | ErrorResponse> {
        try {
            // The daemon may wait on a slow device and then reload its kernel module.
            const response = await this.getClient().put(
                `/devices/${deviceUID}/fan-control-toggle`,
                { enable: enable },
                {
                    timeout: this.daemonTimeoutExtended,
                    signal: AbortSignal.timeout(this.killClientTimeoutExtended),
                },
            )
            this.logDaemonResponse(response, 'Set Fan Control')
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async getAmdGpuOverdrive(): Promise<AmdGpuOverdriveStatus | undefined> {
        try {
            const response = await this.getClient().get('/amd-gpu-overdrive')
            this.logDaemonResponse(response, 'Get AMD GPU Overdrive')
            return plainToInstance(AmdGpuOverdriveStatus, response.data as object)
        } catch (err) {
            this.logError(err)
            return undefined
        }
    }

    async getAmdGpuOverdrivePlan(
        action: OverdriveAction,
    ): Promise<AmdGpuOverdrivePlan | ErrorResponse> {
        try {
            const response = await this.getClient().get('/amd-gpu-overdrive/plan', {
                params: { action },
            })
            this.logDaemonResponse(response, 'Get AMD GPU Overdrive Plan')
            return plainToInstance(AmdGpuOverdrivePlan, response.data as object)
        } catch (err: any) {
            this.logError(err)
            if (err.response) return plainToInstance(ErrorResponse, err.response.data as object)
            return new ErrorResponse('Unknown Cause')
        }
    }

    /**
     * Runs in the background. Without `rebuild`, only the module option is written
     * and the boot image rebuild is left to the user.
     */
    async amdGpuOverdriveEnable(rebuild: boolean): Promise<AmdGpuOverdriveStatus | ErrorResponse> {
        try {
            const response = await this.getClient().post('/amd-gpu-overdrive', { rebuild })
            this.logDaemonResponse(response, 'AMD GPU Overdrive Enable')
            return plainToInstance(AmdGpuOverdriveStatus, response.data as object)
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    /** Runs in the background. */
    async amdGpuOverdriveDisable(): Promise<AmdGpuOverdriveStatus | ErrorResponse> {
        try {
            const response = await this.getClient().delete('/amd-gpu-overdrive')
            this.logDaemonResponse(response, 'AMD GPU Overdrive Disable')
            return plainToInstance(AmdGpuOverdriveStatus, response.data as object)
        } catch (err: any) {
            this.logError(err)
            if (err.response) return plainToInstance(ErrorResponse, err.response.data as object)
            return new ErrorResponse('Unknown Cause')
        }
    }

    async setAseTekDeviceType(
        deviceUID: UID,
        isLegacy690: boolean,
    ): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().patch(`/devices/${deviceUID}/asetek690`, {
                is_legacy690: isLegacy690,
            })
            this.logDaemonResponse(response, 'AseTek Device Type')
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    /** systemd normally restarts the daemon after this. */
    async shutdownDaemon(): Promise<boolean> {
        try {
            const response = await this.getClient().post('/shutdown', {})
            this.logDaemonResponse(response, 'Daemon Shutdown')
            return true
        } catch (err: any) {
            this.logError(err)
            return false
        }
    }

    async loadPlugins(): Promise<PluginsDto> {
        try {
            const response = await this.getClient().get(`/plugins`)
            this.logDaemonResponse(response, 'Load Plugins')
            const dto = plainToInstance(PluginsDto, response.data as object)
            dto.plugins.sort((a, b) => a.id.localeCompare(b.id))
            return dto
        } catch (err: any) {
            this.logError(err)
            return new PluginsDto()
        }
    }

    async loadPluginConfig(pluginId: string): Promise<object | ErrorResponse> {
        try {
            const response = await this.getClient().get(`/plugins/${pluginId}/config`)
            this.logDaemonResponse(response, 'Load Plugin Config')
            if ((response.data as string).length == 0) {
                // empty string response means no config file yet exists
                return {}
            }
            return response.data
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async savePluginConfig(pluginId: string, config: object): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().put(`/plugins/${pluginId}/config`, config)
            this.logDaemonResponse(response, 'Save Plugin Config')
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async hasPluginUi(pluginId: string): Promise<HasUiDto> {
        try {
            const response = await this.getClient().get(`/plugins/${pluginId}/ui`)
            this.logDaemonResponse(response, 'Plugin Has UI')
            return plainToInstance(HasUiDto, response.data as object)
        } catch (err: any) {
            this.logError(err)
            return new HasUiDto()
        }
    }

    // The daemon's error says why a lifecycle action failed, which is all a user can act on.
    private async postPluginAction(
        pluginId: string,
        action: string,
        logName: string,
    ): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().post(`/plugins/${pluginId}/${action}`)
            this.logDaemonResponse(response, logName)
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    startPlugin(pluginId: string): Promise<undefined | ErrorResponse> {
        return this.postPluginAction(pluginId, 'start', 'Start Plugin')
    }

    stopPlugin(pluginId: string): Promise<undefined | ErrorResponse> {
        return this.postPluginAction(pluginId, 'stop', 'Stop Plugin')
    }

    restartPlugin(pluginId: string): Promise<undefined | ErrorResponse> {
        return this.postPluginAction(pluginId, 'restart', 'Restart Plugin')
    }

    async getPluginStatus(pluginId: string): Promise<PluginStatusDto> {
        try {
            const response = await this.getClient().get(`/plugins/${pluginId}/status`)
            this.logDaemonResponse(response, 'Plugin Status')
            return plainToInstance(PluginStatusDto, response.data as object)
        } catch (err: any) {
            this.logError(err)
            return new PluginStatusDto()
        }
    }

    disablePlugin(pluginId: string): Promise<undefined | ErrorResponse> {
        return this.postPluginAction(pluginId, 'disable', 'Disable Plugin')
    }

    enablePlugin(pluginId: string): Promise<undefined | ErrorResponse> {
        return this.postPluginAction(pluginId, 'enable', 'Enable Plugin')
    }

    async listBackups(): Promise<BackupList | ErrorResponse> {
        try {
            const response = await this.getClient().get('/backups')
            this.logDaemonResponse(response, 'List Backups')
            return response.data as BackupList
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async createBackup(): Promise<BackupInfo | ErrorResponse> {
        try {
            // No retry: a retried request after a lost response takes a second backup.
            const response = await this.getClient().post('/backups', undefined, {
                'axios-retry': {
                    retries: 0,
                },
            })
            this.logDaemonResponse(response, 'Create Backup')
            return response.data as BackupInfo
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    /** Stages the backup `name` to be restored when the daemon next starts. */
    async restoreBackup(name: string): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().post('/backups/restore', { name })
            this.logDaemonResponse(response, 'Restore Backup')
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async cancelBackupRestore(): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().delete('/backups/restore')
            this.logDaemonResponse(response, 'Cancel Backup Restore')
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async listTokens(): Promise<AccessTokenInfo[] | ErrorResponse> {
        try {
            const response = await this.getClient().get('/tokens')
            this.logDaemonResponse(response, 'List Tokens')
            return response.data.tokens
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async createToken(
        label: string,
        expiresAt: string | null,
        writeAccess: boolean,
    ): Promise<CreateTokenResponse | ErrorResponse> {
        try {
            const body: CreateTokenRequest = {
                label,
                expires_at: expiresAt,
                write_access: writeAccess,
            }
            const response = await this.getClient().post('/tokens', body, {
                'axios-retry': {
                    retries: 0,
                },
            })
            this.logDaemonResponse(response, 'Create Token')
            return response.data
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    async deleteToken(tokenId: string): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().delete(`/tokens/${tokenId}`)
            this.logDaemonResponse(response, 'Delete Token')
            return undefined
        } catch (err: any) {
            this.logError(err)
            if (err.response) {
                return plainToInstance(ErrorResponse, err.response.data as object)
            } else {
                return new ErrorResponse('Unknown Cause')
            }
        }
    }

    private handleStressTestError(err: any): ErrorResponse {
        if (err.response?.status === 404) {
            return new ErrorResponse('Stress testing requires a daemon update')
        }
        this.logError(err)
        if (err.response) {
            return plainToInstance(ErrorResponse, err.response.data as object)
        }
        return new ErrorResponse('Daemon communication error')
    }

    async startCpuStress(
        threadCount?: number,
        durationSecs?: number,
        backend?: 'stress_ng' | 'built_in',
    ): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().post('/stress-test/cpu', {
                thread_count: threadCount,
                duration_secs: durationSecs,
                backend: backend,
            })
            this.logDaemonResponse(response, 'Start CPU Stress')
            return undefined
        } catch (err: any) {
            return this.handleStressTestError(err)
        }
    }

    async stopCpuStress(): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().delete('/stress-test/cpu')
            this.logDaemonResponse(response, 'Stop CPU Stress')
            return undefined
        } catch (err: any) {
            return this.handleStressTestError(err)
        }
    }

    async listGpusForStress(): Promise<Array<{ id: string; name: string; discrete: boolean }>> {
        try {
            const response = await this.getClient().get('/stress-test/gpus')
            this.logDaemonResponse(response, 'List GPUs')
            return response.data
        } catch {
            return []
        }
    }

    async startGpuStress(
        durationSecs?: number,
        backend?: 'stress_ng' | 'built_in',
        gpuId?: string,
    ): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().post('/stress-test/gpu', {
                duration_secs: durationSecs,
                backend: backend,
                gpu_id: gpuId,
            })
            this.logDaemonResponse(response, 'Start GPU Stress')
            return undefined
        } catch (err: any) {
            return this.handleStressTestError(err)
        }
    }

    async stopGpuStress(): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().delete('/stress-test/gpu')
            this.logDaemonResponse(response, 'Stop GPU Stress')
            return undefined
        } catch (err: any) {
            return this.handleStressTestError(err)
        }
    }

    async startRamStress(
        durationSecs?: number,
        backend?: 'stress_ng' | 'built_in',
    ): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().post('/stress-test/ram', {
                duration_secs: durationSecs,
                backend: backend,
            })
            this.logDaemonResponse(response, 'Start RAM Stress')
            return undefined
        } catch (err: any) {
            return this.handleStressTestError(err)
        }
    }

    async stopRamStress(): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().delete('/stress-test/ram')
            this.logDaemonResponse(response, 'Stop RAM Stress')
            return undefined
        } catch (err: any) {
            return this.handleStressTestError(err)
        }
    }

    async listDrivesForStress(): Promise<
        Array<{ device_path: string; model?: string; size_bytes: number }>
    > {
        try {
            const response = await this.getClient().get('/stress-test/drives')
            this.logDaemonResponse(response, 'List Drives')
            return response.data
        } catch {
            return []
        }
    }

    async startDriveStress(
        devicePath: string,
        threads?: number,
        durationSecs?: number,
        backend?: 'stress_ng' | 'built_in',
    ): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().post('/stress-test/drive', {
                device_path: devicePath,
                threads: threads,
                duration_secs: durationSecs,
                backend: backend,
            })
            this.logDaemonResponse(response, 'Start Drive Stress')
            return undefined
        } catch (err: any) {
            return this.handleStressTestError(err)
        }
    }

    async stopDriveStress(): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().delete('/stress-test/drive')
            this.logDaemonResponse(response, 'Stop Drive Stress')
            return undefined
        } catch (err: any) {
            return this.handleStressTestError(err)
        }
    }

    async stopAllStress(): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().delete('/stress-test')
            this.logDaemonResponse(response, 'Stop All Stress')
            return undefined
        } catch (err: any) {
            return this.handleStressTestError(err)
        }
    }

    async stressTestStatus(): Promise<{
        stress_ng_available: boolean
        cpu_active: boolean
        cpu_duration_secs?: number
        cpu_backend: string
        gpu_active: boolean
        gpu_duration_secs?: number
        gpu_backend: string
        ram_active: boolean
        ram_duration_secs?: number
        ram_backend: string
        drive_active: boolean
        drive_duration_secs?: number
        drive_backend: string
    }> {
        try {
            const response = await this.getClient().get('/stress-test')
            this.logDaemonResponse(response, 'Stress Test Status')
            return response.data
        } catch {
            return {
                stress_ng_available: false,
                cpu_active: false,
                cpu_backend: 'built_in',
                gpu_active: false,
                gpu_backend: 'built_in',
                ram_active: false,
                ram_backend: 'built_in',
                drive_active: false,
                drive_backend: 'built_in',
            }
        }
    }

    /**
     * 409: a diagnosis is already in flight. It runs asynchronously; poll
     * `getCalibrationStatus` to track progress.
     */
    async startCalibration(deviceUID: UID, channelName: string): Promise<boolean | ErrorResponse> {
        try {
            const response = await this.getClient().post(
                `/calibrations/${deviceUID}/channels/${channelName}/start`,
            )
            this.logDaemonResponse(response, 'Start Calibration')
            return true
        } catch (err: any) {
            this.logError(err)
            if (err.response?.data) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    /** 404: nothing was running. */
    async cancelCalibration(deviceUID: UID, channelName: string): Promise<boolean | ErrorResponse> {
        try {
            const response = await this.getClient().post(
                `/calibrations/${deviceUID}/channels/${channelName}/cancel`,
            )
            this.logDaemonResponse(response, 'Cancel Calibration')
            return true
        } catch (err: any) {
            this.logError(err)
            if (err.response?.data) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    /** 409: a batch is already active. The daemon drives the queue; poll its status. */
    async startCalibrationBatch(
        channels: Array<{ device_uid: UID; channel_name: string }>,
        concurrency: number,
    ): Promise<boolean | ErrorResponse> {
        try {
            const response = await this.getClient().post(`/calibrations/batch/start`, {
                channels,
                concurrency,
            })
            this.logDaemonResponse(response, 'Start Calibration Batch')
            return true
        } catch (err: any) {
            this.logError(err)
            if (err.response?.data) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    /**
     * `null`: no batch this session, or a daemon older than the endpoint. That
     * 404 is not logged since this runs on every app load. `undefined`: transport
     * failure, so the caller keeps the last-known value.
     */
    async getCalibrationBatchStatus(): Promise<CalibrationBatchStatus | null | undefined> {
        try {
            const response = await this.getClient().get(`/calibrations/batch`)
            this.logDaemonResponse(response, 'Get Calibration Batch Status')
            return (response.data as CalibrationBatchStatus | null) ?? null
        } catch (err: any) {
            if (err.response?.status === 404) {
                return null
            }
            this.logError(err)
            return undefined
        }
    }

    /** 404: no batch was active. */
    async cancelCalibrationBatch(): Promise<boolean | ErrorResponse> {
        try {
            const response = await this.getClient().post(`/calibrations/batch/cancel`)
            this.logDaemonResponse(response, 'Cancel Calibration Batch')
            return true
        } catch (err: any) {
            this.logError(err)
            if (err.response?.data) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    /** Empty on failure: no calibrations and a network error render the same. */
    async getAllCalibrations(): Promise<CalibrationEntry[]> {
        try {
            const response = await this.getClient().get(`/calibrations`)
            this.logDaemonResponse(response, 'Get All Calibrations')
            const data = response.data as { calibrations?: CalibrationEntry[] }
            return data.calibrations ?? []
        } catch (err: any) {
            this.logError(err)
            return []
        }
    }

    async getCalibration(deviceUID: UID, channelName: string): Promise<Calibration | undefined> {
        try {
            const response = await this.getClient().get(
                `/calibrations/${deviceUID}/channels/${channelName}`,
            )
            this.logDaemonResponse(response, 'Get Calibration')
            return response.data as Calibration
        } catch (err: any) {
            if (err.response?.status === 404) {
                return undefined
            }
            this.logError(err)
            return undefined
        }
    }

    /** `false`: nothing was stored (404). */
    async deleteCalibration(deviceUID: UID, channelName: string): Promise<boolean | ErrorResponse> {
        try {
            const response = await this.getClient().delete(
                `/calibrations/${deviceUID}/channels/${channelName}`,
            )
            this.logDaemonResponse(response, 'Delete Calibration')
            return true
        } catch (err: any) {
            if (err.response?.status === 404) {
                return false
            }
            this.logError(err)
            if (err.response?.data) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    /** `null` clears an override. `undefined`: no calibration stored (404). */
    async patchCalibrationOverrides(
        deviceUID: UID,
        channelName: string,
        body: {
            kick_boost_override: boolean | null
            kick_duration_override_ms: number | null
            walk_after_kick_override: boolean | null
        },
    ): Promise<Calibration | undefined | ErrorResponse> {
        try {
            const response = await this.getClient().patch(
                `/calibrations/${deviceUID}/channels/${channelName}/overrides`,
                body,
            )
            this.logDaemonResponse(response, 'Set Calibration Overrides')
            return response.data as Calibration
        } catch (err: any) {
            if (err.response?.status === 404) {
                return undefined
            }
            this.logError(err)
            if (err.response?.data) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    /**
     * Order and length match the request. 409: a stepped calibration is written
     * through unmapped, so there is nothing to convert.
     */
    async mapCalibrationDuties(
        deviceUID: UID,
        channelName: string,
        deviceDuties: Array<number>,
    ): Promise<Array<number> | undefined | ErrorResponse> {
        try {
            const response = await this.getClient().post(
                `/calibrations/${deviceUID}/channels/${channelName}/map`,
                { device_duties: deviceDuties },
            )
            this.logDaemonResponse(response, 'Map Calibration Duties')
            return (response.data as { true_duties: Array<number> }).true_duties
        } catch (err: any) {
            if (err.response?.status === 404) {
                return undefined
            }
            this.logError(err)
            if (err.response?.data) {
                const errorResponse = plainToInstance(ErrorResponse, err.response.data as object)
                errorResponse.status = err.response.status
                return errorResponse
            }
            return new ErrorResponse('Unknown Cause')
        }
    }

    /** No diagnosis yet is a 200 `NotStarted`, so `undefined` means a transport error. */
    async getCalibrationStatus(
        deviceUID: UID,
        channelName: string,
    ): Promise<CalibrationStatus | undefined> {
        try {
            const response = await this.getClient().get(
                `/calibrations/${deviceUID}/channels/${channelName}/status`,
            )
            this.logDaemonResponse(response, 'Get Calibration Status')
            return response.data as CalibrationStatus
        } catch (err: any) {
            this.logError(err)
            return undefined
        }
    }
}
