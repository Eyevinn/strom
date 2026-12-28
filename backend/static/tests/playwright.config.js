// Browser tests for the served WHEP/WHIP pages. Chromium only (headless).
// Run from this directory: `npm ci && npx playwright install chromium && npx playwright test`.
const { defineConfig } = require('@playwright/test');

module.exports = defineConfig({
    testDir: '.',
    // `*.pw.js`, not `*.test.js`: the Static JS job runs every `*.test.js` with `node --test`.
    testMatch: '*.pw.js',
    timeout: 60_000,
    expect: { timeout: 15_000 },
    // Each test builds its own browser context and answering page; nothing is shared.
    fullyParallel: true,
    retries: 0,
    reporter: process.env.CI ? [['list'], ['github']] : 'list',
    use: {
        browserName: 'chromium',
        headless: true,
        launchOptions: {
            args: [
                // The listener has to click to get audible playback, as in a real browser.
                '--autoplay-policy=user-gesture-required',
                // Two pages in one browser talk over loopback: let ICE use it and do not
                // hide host candidates behind mDNS names that a sandbox may not resolve.
                '--allow-loopback-in-peer-connection',
                '--disable-features=WebRtcHideLocalIpsWithMdns',
                // WHIP ingest calls getUserMedia: synthetic camera and microphone, no prompt.
                '--use-fake-device-for-media-stream',
                '--use-fake-ui-for-media-stream',
            ],
        },
    },
});
