// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

export enum LcDriverType {
    Aquacomputer = 'Aquacomputer',
    CommanderPro = 'CommanderPro',
    Kraken2 = 'Kraken2',
    KrakenX3 = 'KrakenX3',
    KrakenZ3 = 'KrakenZ3',
    MockKrakenZ3 = 'MockKrakenZ3',
    SmartDevice = 'SmartDevice',
    SmartDevice2 = 'SmartDevice2',
    H1V2 = 'H1V2',
    HydroPlatinum = 'HydroPlatinum',
    CorsairHidPsu = 'CorsairHidPsu',
    RgbFusion2 = 'RgbFusion2',
    AuraLed = 'AuraLed',
    CommanderCore = 'CommanderCore',
    NzxtEPsu = 'NzxtEPsu',
    Modern690Lc = 'Modern690Lc',
    MsiAcpiEc = 'MsiAcpiEc',
    Hydro690Lc = 'Hydro690Lc',
    Legacy690Lc = 'Legacy690Lc',
    HydroPro = 'HydroPro',
    EvgaPascal = 'EvgaPascal',
    RogTuring = 'RogTuring',
    Ddr4Temperature = 'Ddr4Temperature',
    VengeanceRgb = 'VengeanceRgb',
}

/** Driver names are model names, which are not translated. */
export function getLcDriverTypeDisplayName(type: LcDriverType): string {
    return String(type)
}
