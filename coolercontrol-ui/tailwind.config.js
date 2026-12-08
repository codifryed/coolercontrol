// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

const colors = require('tailwindcss/colors')

module.exports = {
    content: ['./index.html', './src/**/*.{vue,js,ts,jsx,tsx}'],
    darkMode: 'selector',
    plugins: [
        require('tailwindcss-themer')({
            defaultTheme: {
                extend: {
                    // Shown for the pre-JS flash; a copy of dark-theme.
                    colors: {
                        accent: '#4d8cff',
                        'accent-gradient-to': '#ff21ff',
                        // Placeholders: ThemeColorsStore recomputes --colors-accent-fg and
                        // --colors-error-fg per theme at runtime.
                        'accent-fg': '#1b1e23',
                        'error-fg': '#f5f6f9',
                        'bg-one': '#1b1e23',
                        'bg-two': '#2c313c',
                        'border-one': '#8a95aa40',
                        'surface-hover': 'rgba(255, 255, 255, 0.05)',
                        'text-color': '#dce1ec',
                        'text-color-secondary': '#8a95aa',
                        white: '#f5f6f9',
                        pink: '#ff007f',
                        green: '#00ff7f',
                        success: '#00ff7f',
                        red: '#ff5555',
                        error: '#ff5555',
                        yellow: '#f1fa8c',
                        warning: '#f1fa8c',
                        blue: '#568af2',
                        info: '#568af2',
                    },
                },
            },
            themes: [
                // The last applicable theme here takes precedence. No mediaQuery on any
                // theme: SettingsStore applies the theme class itself.
                {
                    name: 'system-theme',
                    selectors: ['.system-theme'],
                    extend: {
                        colors: {
                            accent: 'AccentColor',
                            // No gradient: the OS palette offers no second brand color.
                            'accent-gradient-to': 'AccentColor',
                            'bg-one': 'Canvas',
                            'bg-two': 'ButtonFace',
                            'border-one': 'ButtonBorder',
                            'surface-hover': 'rgba(255, 255, 255, 0.05)',
                            'text-color': 'CanvasText',
                            'text-color-secondary': 'GreyText',
                            white: '#f5f6f9',
                            pink: '#ff007f',
                            green: '#00ff7f',
                            success: '#00ff7f',
                            red: '#ff5555',
                            error: '#ff5555',
                            yellow: '#f1fa8c',
                            warning: '#f1fa8c',
                            blue: '#568af2',
                            info: '#568af2',
                        },
                    },
                },
                {
                    name: 'high-contrast-dark',
                    selectors: ['.high-contrast-dark'],
                    extend: {
                        colors: {
                            accent: '#00ff00',
                            // Flat: a gradient would undercut the contrast guarantee.
                            'accent-gradient-to': '#00ff00',
                            'bg-one': '#000000',
                            'bg-two': '#000000',
                            'border-one': '#ffffff',
                            'surface-hover': 'rgba(255, 255, 255, 0.25)',
                            'text-color': '#ffffff',
                            'text-color-secondary': '#ffffff',
                            white: '#ffffff',
                            pink: '#ff00ff',
                            green: '#00ff00',
                            success: '#00ff00',
                            red: '#ff0000',
                            error: '#ff0000',
                            yellow: '#ffff00',
                            warning: '#ffff00',
                            blue: '#00a0ff',
                            info: '#00a0ff',
                        },
                    },
                },
                {
                    name: 'high-contrast-light',
                    selectors: ['.high-contrast-light'],
                    extend: {
                        colors: {
                            accent: '#0000ff',
                            // Flat: a gradient would undercut the contrast guarantee.
                            'accent-gradient-to': '#0000ff',
                            'bg-one': '#ffffff',
                            'bg-two': '#ffffff',
                            'border-one': '#000000',
                            'surface-hover': 'rgba(0, 0, 0, 0.25)',
                            'text-color': '#000000',
                            'text-color-secondary': '#000000',
                            white: '#ffffff',
                            pink: '#ff00ff',
                            green: '#00ff00',
                            // Pure green and yellow are unreadable on white;
                            // these hold AAA against the theme's background.
                            success: '#14532d',
                            red: '#ff0000',
                            error: '#ff0000',
                            yellow: '#ffff00',
                            warning: '#713f12',
                            blue: '#0000ff',
                            info: '#0000ff',
                        },
                    },
                },
                {
                    name: 'light-theme',
                    selectors: ['.light-theme'],
                    extend: {
                        colors: {
                            accent: '#4d8cff',
                            // The brand magenta washes out on a light ground, so it
                            // deepens within its own hue, as success/warning do below.
                            'accent-gradient-to': '#cc00cc',
                            'bg-one': '#f5f6f9',
                            'bg-two': '#dfe0e0',
                            'border-one': '#3c454d',
                            'surface-hover': 'rgba(0, 0, 0, 0.05)',
                            'text-color': '#495057',
                            'text-color-secondary': '#6c757d',
                            white: '#f5f6f9',
                            pink: '#ff007f',
                            green: '#00ff7f',
                            // Bright green and pale yellow wash out on light surfaces,
                            // so the status colors darken to keep WCAG AA against
                            // bg-one and bg-two. The palette hues stay: they only
                            // tint tag backgrounds.
                            success: '#166534',
                            red: '#ff5555',
                            error: '#ff5555',
                            yellow: '#f1fa8c',
                            warning: '#854d0e',
                            blue: '#568af2',
                            info: '#568af2',
                        },
                    },
                },
                {
                    name: 'dark-theme',
                    selectors: ['.dark-theme'],
                    extend: {
                        colors: {
                            accent: '#4d8cff',
                            'accent-gradient-to': '#ff21ff',
                            'bg-one': '#1b1e23',
                            'bg-two': '#2c313c',
                            'border-one': '#484d5a',
                            'surface-hover': 'rgba(255, 255, 255, 0.05)',
                            'text-color': '#dce1ec',
                            'text-color-secondary': '#8a95aa',
                            white: '#f5f6f9',
                            pink: '#ff007f',
                            green: '#00ff7f',
                            success: '#00ff7f',
                            red: '#ff5555',
                            error: '#ff5555',
                            yellow: '#f1fa8c',
                            warning: '#f1fa8c',
                            blue: '#568af2',
                            info: '#568af2',
                        },
                    },
                },
            ],
        }),
    ],
    theme: {
        colors: {
            transparent: 'transparent',
            current: 'currentColor',
            black: colors.black,
            white: '#f5f6f9',
            pink: '#ff007f',
            success: '#00ff7f',
            error: '#ff5555',
            warning: '#f1fa8c',
            info: '#568af2',
            gray: colors.zinc,
            purple: colors.purple,
        },
        extend: {
            fontFamily: {
                // The interface-font setting swaps both roles at the variable.
                numeric: 'var(--font-numeric)',
            },
            keyframes: {
                'hue-rotate': {
                    from: { filter: 'hue-rotate(0deg)' },
                    to: { filter: 'hue-rotate(360deg)' },
                },
            },
            animation: {
                'pulse-fast': 'pulse 1.5s cubic-bezier(0.4, 0, 0.6, 1) infinite',
                'spin-slow': 'spin 2s linear infinite',
                'hue-rotate': 'hue-rotate 2.0s linear infinite',
            },
            boxShadow: {
                // Elevation for floating overlays; shadow-md is invisible on dark surfaces.
                overlay: '0 4px 8px -1px rgb(0 0 0 / 0.5), 0 10px 24px -6px rgb(0 0 0 / 0.4)',
                // Larger floating panels (menus, popovers, pickers) need a bigger
                // shadow than tooltips to read as equally elevated.
                'overlay-lg':
                    '0 8px 20px -2px rgb(0 0 0 / 0.55), 0 24px 56px -10px rgb(0 0 0 / 0.45)',
            },
            // No extend.colors: themed colors come from tailwindcss-themer and fixed ones from
            // theme.colors; extending here conflicted with that split.
        },
    },
}
