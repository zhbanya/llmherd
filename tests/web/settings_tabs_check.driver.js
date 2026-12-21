// Demo-mode assertion driver for the Settings page: tabs, the rows that
// joined late, and the Reload config move. Append this file's body to a copy
// of src/web/index.html and run it headless (see settings_tabs_check.sh):
//   <chromium> --enable-logging=stderr --virtual-time-budget=20000 \
//     --screenshot=out.png "file://<copy>/index.html?demo=1"
// Console prints "ASSERT PASS/FAIL <name>" per check.
addEventListener('load', () => {
  const A = (name, ok, extra) => console.log(`ASSERT ${ok ? 'PASS' : 'FAIL'} ${name}${extra ? ' — ' + extra : ''}`);
  const $ = s => document.querySelector(s);
  const val = k => (S.settings?.fields.find(f => f.key === k) || {}).value;
  const set = (sel, v, ev = 'input') => { const el = $(sel); el.value = v; el.dispatchEvent(new Event(ev, { bubbles: true })); };

  setTimeout(() => { location.hash = '#settings'; }, 300);

  // The tab strip: seven tabs, and exactly one panel open.
  setTimeout(() => {
    const tabs = document.querySelectorAll('#set-tools .seg.set-tabs input[data-tab]');
    A('settings-tabs-count', tabs.length === 7, `${tabs.length} tabs`);
    A('settings-tabs-one', document.querySelectorAll('#set-form .set-panel').length === 1
      && !!$('#set-form [data-row="timeout"]'), 'one panel, Limits open');
    A('settings-tabs-reload-here', !!$('#set-tools [data-action="reload-config"]')
      && !document.querySelector('header.topbar [data-action="reload-config"]'),
      'Reload config sits in the save bar, not the top bar');
  }, 1400);

  // A draft spans tabs: dirty in Limits, still dirty in Routing, saved once.
  setTimeout(() => { set('#set-timeout', '500'); }, 1700);
  setTimeout(() => {
    A('settings-tabs-draft-kept', S.draft.get('timeout') === 500, `draft ${S.draft.get('timeout')}`);
    $('input[data-tab="routing"]').click();
  }, 1900);
  setTimeout(() => {
    // Routing kept only the routing knobs: the tenant rows live on their own tab.
    A('settings-routing-lean', !!$('#set-form [data-row="sticky_ttl"]')
      && !$('#set-form [data-row="ip_identity"]') && !$('#set-form [data-row="label_autopin"]')
      && !$('#set-form [data-row="tenant_priority"]'), 'Routing holds none of the tenant rows');
    $('input[data-tab="tenants"]').click();
  }, 2200);
  setTimeout(() => {
    const cb = $('#set-ip_identity');
    A('settings-tenants-rows', !!cb
      && !!$('#set-form [data-row="label_autopin"]') && !!$('#set-form [data-row="tenant_priority"]')
      && S.draft.get('timeout') === 500 && !$('#set-form [data-row="timeout"]'),
      'Tenants rows present; draft survives the switch; Limits rows are off screen');
    cb.click();
  }, 2500);
  setTimeout(() => {
    $('[data-action="settings-save"]').click();
  }, 2800);
  setTimeout(() => {
    A('settings-tabs-draft', S.draft.size === 0 && val('timeout') === 500 && val('ip_identity') === false,
      `timeout ${val('timeout')}, ip_identity ${val('ip_identity')}`);
  }, 3900);

  // A deep link opens the named tab.
  setTimeout(() => { location.hash = '#settings/review'; route(); }, 4000);
  setTimeout(() => {
    A('settings-tabs-deeplink', !!$('#set-form [data-row="review_concurrency"]')
      && $('input[data-tab="review"]').checked, 'the Review panel is open');
    location.hash = '#settings/tenants'; route();
  }, 4300);
  setTimeout(() => {
    A('settings-tenants-deeplink', !!$('#set-form [data-row="ip_identity"]')
      && $('input[data-tab="tenants"]').checked, 'the Tenants panel is open');
    location.hash = '#settings/audit'; route();
  }, 4500);

  // The audit's float and comma-list knobs: the list drafts an array, a
  // sub-one float saves, and the panel rows exist.
  setTimeout(() => {
    A('settings-audit-rows', !!$('#set-form [data-row="audit_watch_floor"]')
      && !!$('#set-form [data-row="audit_guard_model"]')
      && !!$('#set-form [data-row="audit_extra_watch_hosts"]'));
    set('#set-audit_extra_watch_hosts', 'a.com, b.com');
    set('#set-audit_watch_floor', '0.7');
  }, 5100);
  setTimeout(() => {
    const d = S.draft.get('audit_extra_watch_hosts');
    A('settings-list-fold', Array.isArray(d) && d.join(',') === 'a.com,b.com', JSON.stringify(d));
    $('[data-action="settings-save"]').click();
  }, 5400);
  setTimeout(() => {
    const hosts = val('audit_extra_watch_hosts');
    A('settings-audit-saved', Array.isArray(hosts) && hosts.join(',') === 'a.com,b.com' && val('audit_watch_floor') === 0.7,
      `hosts ${JSON.stringify(hosts)}, floor ${val('audit_watch_floor')}`);
  }, 6500);

  // An unknown tab slug falls back to the first tab, and the Reload config
  // button (mocked here) re-reads and redraws the form under the open tab.
  setTimeout(() => { location.hash = '#settings/bogus'; route(); }, 6900);
  setTimeout(() => {
    A('settings-tabs-bogus-slug', !!$('#set-form [data-row="timeout"]') && $('input[data-tab="limits"]').checked,
      'unknown slug opens Limits');
    document.querySelector('#set-tools [data-action="reload-config"]').click();
  }, 7300);
  setTimeout(() => {
    const flashes = document.querySelectorAll('#toasts .flash');
    const flash = flashes[flashes.length - 1];
    A('settings-reload-click', !!flash && /config reloaded/.test(flash.textContent)
      && !!$('#set-form [data-row="timeout"]'), flash ? flash.textContent : 'no toast');
  }, 8600);
});
