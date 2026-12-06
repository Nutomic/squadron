import { mount } from 'svelte';
import './app.css';
import LaunchDialog from './LaunchDialog.svelte';

// Decision 11: htmx polling everywhere — the Svelte island is ONLY the
// launch dialog now (the runs grid and the lanes view are server-rendered
// htmx fragments; no SSE).
const launch = document.getElementById('launch-island');
if (launch) {
  launch.innerHTML = '';
  mount(LaunchDialog, {
    target: launch,
    props: {
      csrfToken: launch.dataset.csrfToken
    }
  });
}
