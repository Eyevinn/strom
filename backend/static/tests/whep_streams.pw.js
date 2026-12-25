// The WHEP stream list (backend/static/whep/streams.html), loaded unmodified in Chromium.
const { test, expect } = require('@playwright/test');
const { ORIGIN, serve } = require('./pw_helpers');

test('lists the streams the API reports, in natural order, with their track mix', async ({ browser }) => {
    const context = await browser.newContext();
    await serve(context, {
        api: (request, url) => {
            if (url.pathname === '/api/whep-streams') {
                return {
                    json: {
                        streams: [
                            { endpoint_id: 'cam-10', num_audio_tracks: 1, num_video_tracks: 1 },
                            { endpoint_id: 'cam-2', num_audio_tracks: 2, num_video_tracks: 3 },
                        ],
                    },
                };
            }
        },
    });
    const page = await context.newPage();
    await page.goto(ORIGIN + '/player/whep-streams');

    const cards = page.locator('.stream-card');
    await expect(cards).toHaveCount(2);
    await expect(cards.locator('.stream-id')).toHaveText(['cam-2', 'cam-10']);
    await expect(cards.locator('.stream-mode')).toHaveText(['3x Video + 2x Audio', 'Video + Audio']);
    await expect(page.locator('#noStreams')).toBeHidden();
    await context.close();
});

test('shows the empty state when no stream is published', async ({ browser }) => {
    const context = await browser.newContext();
    await serve(context, { api: (r, url) => (url.pathname === '/api/whep-streams' ? { json: { streams: [] } } : undefined) });
    const page = await context.newPage();
    await page.goto(ORIGIN + '/player/whep-streams');
    await expect(page.locator('#noStreams')).toBeVisible();
    await expect(page.locator('.stream-card')).toHaveCount(0);
    await context.close();
});
