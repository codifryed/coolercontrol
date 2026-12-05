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

/**
 * This is a Daemon Client class that handles all the direct communication with the daemon API.
 * To be used in the Device Store.
 */
export default class DaemonClient {
    public readonly daemonURL: string
    // This is used specifically for SSE connections, which work better with http in Chrome
    // public readonly daemonHttpURL: string
    // the daemon shouldn't take this long to respond, otherwise there's something wrong - aka not present:
    private daemonTimeout: number = 10_000
    private daemonTimeoutExtended: number = 15_000 // this is for image processing calls that can take significantly longer
    private daemonInitialConnectionTimeout: number = 20_000 // to allow extra time for the daemon to come up
    private daemonCompleteHistoryTimeout: number = 30_000 // takes a long time on a slow connection
    private killClientTimeout: number = 11_000
    private killClientTimeoutExtended: number = 16_000 // this is for image processing calls that can take significantly longer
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
        // this.daemonHttpURL = `http://${daemonAddress}:${daemonPort}/`
    }

    /**
     * Get the CoolerControl Daemon API Client. We generate a new instance for every call because otherwise the instance
     * holds on to the responses for its lifetime, never releasing them for GC.
     * @private
     */
    private getClient(): AxiosInstance {
        const client = axios.create({
            baseURL: this.daemonURL,
            timeout: this.daemonTimeout,
            signal: AbortSignal.timeout(this.killClientTimeout),
            withCredentials: true,
            responseType: 'json',
            transitional: {
                // `false` - throw SyntaxError if JSON parsing failed (Note: responseType must be set to 'json'):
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

    /** Called when the daemon refuses a save over a config file changed on disk. */
    setChangedOnDiskCallback(callback: () => void): void {
        this.changedOnDiskCallback = callback
    }

    /** The daemon started in safe mode. Known from the handshake, before login. */
    safeMode: boolean = false
    /** The daemon found the UI settings file invalid, so nothing is saved to it. */
    uiSettingsInvalid: boolean = false

    /**
     * Makes a request handshake to confirm basic daemon connectivity.
     */
    async handshake(quick: boolean = false): Promise<boolean> {
        try {
            // first connection attempt should work harder; a quick one is a single short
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
            // this.logDaemonResponse(response, 'Logs')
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
            this.logDaemonResponse(response, 'Login')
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
            this.logDaemonResponse(response, 'Login')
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

    /**
     * Requests all devices from the daemon.
     */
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

    /**
     * requests and loads all the statuses for each device.
     */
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

    /**
     * Requests the most recent status for all devices and adds it to the current status array
     */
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

    /**
     * Fetches the running per-channel min/max/avg/count stats from the daemon.
     * Returns an empty response on failure so callers can render a sane baseline.
     */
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

    /**
     * Reads the extra attributes the driver reports for one channel (limits, fan target).
     * Returns an empty list on failure, including daemons older than the endpoint.
     */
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

    /**
     * Resets all running stats on the daemon and returns the new baseline
     * (count=1, min=max=avg=most-recent-value per channel).
     */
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

    /**
     * Sends the UI Settings to the daemon for persistence.
     * @param uiSettings {UISettingsDTO}
     */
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

    /**
     * Retrieves the persisted UI Settings from the daemon.
     * @returns {UISettingsDTO}
     */
    async loadUISettings(): Promise<UISettingsDTO> {
        try {
            const response = await this.getClient().get('/settings/ui')
            this.logDaemonResponse(response, 'Load UI Settings')
            if ((response.data as string).length == 0) {
                // new blank config file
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

    /**
     * Retrieves the sparse user-defined name overrides document.
     */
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

    /**
     * Sets or removes (null) the user-defined display name for a device.
     */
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

    /**
     * Sets or removes (null) the user-defined display label for a channel.
     */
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

    /**
     * Retrieves general CoolerControl settings from the daemon
     */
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

    /**
     * Persists and applies general CoolerControl settings
     */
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

    /**
     * Retrieves the system power profiles, the active one, and the profile to Mode mapping.
     * Undefined when the request fails, which is not the same as a daemon offering no profiles.
     */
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

    /**
     * Replaces the power profile to Mode mapping. Every referenced Mode must exist.
     */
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

    /**
     * Retrieves general CoolerControl settings for All Devices from the daemon
     */
    async loadCCAllDeviceSettings(): Promise<CoolerControlAllDeviceSettingsDTO> {
        try {
            const response = await this.getClient().get('/settings/devices')
            this.logDaemonResponse(response, 'Load CC Settings for All devices')
            return plainToInstance(CoolerControlAllDeviceSettingsDTO, response.data as object)
        } catch (err: any) {
            this.logError(err)
            // This is loaded at startup, hence simple Error log and continue
            return new CoolerControlAllDeviceSettingsDTO()
        }
    }

    /**
     * Retrieves general CoolerControl settings for a specific Device from the daemon
     */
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
     * Persists and applies general CoolerControl settings for a specific device.
     * Returns `true` on success or an `ErrorResponse` carrying the daemon's
     * message on failure (e.g. when a disable would orphan a Profile temp source
     * or a Custom Sensor source).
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

    /**
     * Requests the Device Settings set for the specified Device UID.
     * Will return an empty array if there are no Settings for the device.
     * @param deviceUID
     */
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

    /**
     * Applies the specified device setting to the daemon.
     * @param deviceUID
     * @param channelName
     * @param setting
     */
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

    /**
     * Applies the specified device setting to the daemon.
     * @param deviceUID
     * @param channelName
     * @param setting
     */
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

    /**
     * Applies the specified device setting to the daemon.
     * @param deviceUID
     * @param channelName
     * @param setting
     */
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
                // Needed as Axios does not support a dynamic response type (different response type for success & error)
                // see: https://github.com/axios/axios/issues/2434 (closed...)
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
                // Needed as Axios does not support a dynamic response type (different response type for success & error)
                // see: https://github.com/axios/axios/issues/2434 (closed...)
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

    /**
     * Applies the specified device setting to the daemon.
     * @param deviceUID
     * @param channelName
     * @param setting
     */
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

    /**
     * Applies the specified device setting to the daemon.
     * @param deviceUID
     * @param channelName
     * @param setting
     */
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

    /**
     * Applies the specified device setting to the daemon.
     * @param deviceUID
     * @param channelName
     */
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

    /**
     * Retrieves the persisted Functions from the daemon.
     * @returns {FunctionsDTO}
     */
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

    /**
     * Sends the Functions to the daemon for persistence of order ONLY.
     * @param functions {FunctionsDTO}
     */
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

    /**
     * Sends the newly created Function to the daemon for persistence.
     * @param fun
     */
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

    /**
     * Sends the newly updated Function to the daemon for persistence and updating of settings.
     * @param fun
     */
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

    /**
     * Deletes the function from the daemon with the associated UID.
     * It also updates any settings that are affected.
     * @param functionsUID
     */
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

    /**
     * Retrieves the persisted Profiles from the daemon.
     * @returns {ProfilesDTO}
     */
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

    /**
     * Sends the Profiles to the daemon for persistence of order ONLY.
     * @param profiles {ProfilesDTO}
     */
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

    /**
     * Sends the newly created Profile to the daemon for persistence.
     * @param profile
     */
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

    /**
     * Sends the newly updated Profile to the daemon for persistence and updating of settings.
     * @param profile
     */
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
     * Asks the daemon to generate a proposed set of profiles, functions, and custom sensors for
     * the given fan assignments and presets. Nothing is persisted: the proposal is previewed and
     * the user confirms before the normal save endpoints persist it. Returns undefined on error.
     * @param request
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

    /**
     * Deletes the Profile from the daemon with the associated UID.
     * It also updates any settings that are affected.
     * @param profileUID
     */
    async deleteProfile(profileUID: UID): Promise<boolean> {
        try {
            const response = await this.getClient().delete(`/profiles/${profileUID}`)
            this.logDaemonResponse(response, 'Delete Profile')
            return true
        } catch (err) {
            this.logError(err)
            return false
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
        // This action will also deactivate the mode if it is not currently active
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

    /**
     * This function retrieves custom sensors data from a server and returns an array of CustomSensor
     * instances.
     * @returns An array of CustomSensor objects is being returned.
     */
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

    /**
     * The function `getCustomSensor` retrieves a custom sensor by its ID and returns either the custom
     * sensor object or an error response.
     * @param {string} customSensorID - The `customSensorID` parameter is a string that represents the ID
     * of a custom sensor. It is used to retrieve information about a specific custom sensor from the
     * server.
     * @returns The function `getCustomSensor` returns a Promise that resolves to either a `CustomSensor`
     * object or an `ErrorResponse` object.
     */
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

    /**
     * The function `saveCustomSensor` saves a custom sensor by making a POST request to the
     * daemon and returns a boolean indicating whether the operation was successful or not.
     * @param {CustomSensor} sensor - The `sensor` parameter is an object of type `CustomSensor`. It
     * represents a custom sensor that needs to be saved.
     * @returns a Promise<boolean>.
     */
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

    /**
     * The function `updateCustomSensor` updates a custom sensor by making a PUT request to the daemon
     * and returns a boolean indicating whether the update was successful or not.
     * @param {CustomSensor} sensor - The `sensor` parameter is an object of type `CustomSensor`. It
     * represents the sensor that needs to be updated.
     * @returns a Promise<boolean>.
     */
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

    /**
     * The function `deleteCustomSensor` is an asynchronous function that deletes a custom sensor by its
     * ID and returns a boolean indicating whether the deletion was successful or not.
     * @param {String} customSensorID - The `customSensorID` parameter is a string that represents the ID
     * of the custom sensor that you want to delete.
     * @returns a Promise that resolves to a boolean value.
     */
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
     * The paste-ready hardware support report. Generated by the daemon, which
     * is the only thing that can enumerate liquidctl devices safely. `full`
     * adds the whole hwmon tree; the compact default is trimmed to stay
     * pasteable.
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

    /**
     * Enables or Disables ThinkPad Fan Control.
     */
    async thinkPadFanControl(enable: boolean): Promise<undefined | ErrorResponse> {
        try {
            const response = await this.getClient().put('/thinkpad-fan-control', { enable: enable })
            this.logDaemonResponse(response, 'ThinkPad Fan Control')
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

    /** The AMD GPU overdrive setup state. Undefined when it could not be read. */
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

    /** What enabling or disabling AMD GPU overdrive would do, for the user to confirm. */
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
     * Starts AMD GPU overdrive setup, which then runs in the background. Without `rebuild`,
     * only the module option is written and the boot image rebuild is left to the user.
     * Returns the new state or an ErrorResponse.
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

    /**
     * Starts removing the AMD GPU overdrive setting, which then runs in the background.
     * Returns the new state or an ErrorResponse.
     */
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

    /**
     * Sets the AseTek device driver type.
     */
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

    /**
     * Sends a shutdown signal to the daemon. Systemd normally will restart the services automatically.
     */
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

    /* Plugins */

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

    /* Config Backups */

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

    /* Access Tokens */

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

    /* Stress Test */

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
     * Start a per-channel calibration diagnosis. Returns `true` on
     * 202 Accepted; an ErrorResponse on 409 (already in flight) or
     * any other failure. The diagnosis itself runs asynchronously on
     * the daemon; poll `getCalibrationStatus` to track progress.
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

    /**
     * Cancel the in-flight calibration for a channel. Returns `true`
     * on success, `ErrorResponse` when nothing was running (404).
     */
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

    /**
     * Begin a calibration batch. Returns `true` on 202, an
     * ErrorResponse on 409 (a batch is already active) or other failure.
     * The daemon drives the queue; poll `getCalibrationBatchStatus`.
     */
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
     * Fetch the active or most recent calibration batch. Returns `null`
     * when no batch has run this session (or the daemon predates this
     * endpoint), `undefined` on transport failure (so the caller keeps
     * the last-known value). This is polled on every app load, so a 404
     * is treated as "no batch" silently rather than logged as an error.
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

    /**
     * Cancel the active calibration batch. Returns `true` on success,
     * `ErrorResponse` when none was active (404).
     */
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

    /**
     * Fetch every persisted calibration in a single request. Returns
     * an empty array on transport failure so callers don't need to
     * distinguish "no calibrations" from "network error" -- both
     * render the same in the UI (no tree pill).
     */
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

    /**
     * Fetch the persisted calibration for a channel. Returns
     * `undefined` when no calibration is stored (HTTP 404).
     */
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

    /**
     * Delete the persisted calibration for a channel. Returns
     * `true` when an entry was removed, `false` when there was
     * nothing to delete, `ErrorResponse` on any other failure.
     */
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

    /**
     * Replace the kick-boost, kick-duration, and walk-down override
     * fields on a stored calibration. All fields in the body are sent
     * unconditionally; `null` clears the corresponding override.
     * Returns the updated `Calibration` on success, `undefined` on
     * 404 (no calibration stored), `ErrorResponse` on other failures.
     */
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
     * Map device duties to the true duties that reproduce them on a
     * calibrated channel. Order and length match the request. Returns
     * `undefined` when the channel has no stored calibration, and an
     * `ErrorResponse` for a stepped calibration (409), which is written
     * through unmapped and so has nothing to convert.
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

    /**
     * Poll the calibration status for a channel. Always returns a
     * `CalibrationStatus` on success (the daemon represents "no
     * diagnosis ever observed" as a `NotStarted` variant rather
     * than HTTP 404). Returns `undefined` only on transport errors.
     */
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
