import { mount } from 'svelte'
import './app.css'
import App from './App.svelte'
import StartupError from './lib/StartupError.svelte'
import { startupError } from './lib/api'

const target = document.getElementById('app')!

// Without its database the app cannot show any mail; say why instead.
const failure = await startupError().catch(() => null)
const app = failure ? mount(StartupError, { target, props: { failure } }) : mount(App, { target })

export default app
