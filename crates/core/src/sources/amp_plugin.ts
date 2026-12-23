import type { PluginAPI } from '@ampcode/plugin'
import { spawn } from 'node:child_process'
import { basename } from 'node:path'

export const description = 'Lets Kairos track your focus time in Amp.'

const KAIROS = '__KAIROS__'

function send(event: object) {
	try {
		const p = spawn(KAIROS, ['amp-event'], { stdio: ['pipe', 'ignore', 'ignore'], windowsHide: true })
		p.on('error', () => {})
		p.stdin.on('error', () => {})
		p.stdin.end(JSON.stringify(event))
	} catch {}
}

export default function (amp: PluginAPI) {
	const typed = new Map<string, Promise<boolean>>()
	const working = new Set<string>()
	const seen = new Set<string>()
	let runner: Promise<boolean> | undefined
	let version: string | undefined
	if (/^amp(-executor)?(\.exe)?$/i.test(basename(process.execPath))) {
		amp.$`${process.execPath} --version`.then(
			r => (version = r.stdout.trim().split(/\s+/)[0] || undefined),
			() => {},
		)
	}
	const base = (thread: string) => {
		const root = amp.system.workspaceRoot
		return { ts: Date.now() / 1000, thread, root: root ? amp.helpers.filePathFromURI(root) : null }
	}

	// Amp's desktop app runs its threads in an `amp --no-tui` of its own. `amp -x` has no screen either, but is a script's.
	const isRunner = () =>
		(runner ??= (async () => {
			if (process.env.AMP_RUNNER_SUPERVISOR_PID || /^amp-executor/i.test(basename(process.execPath))) return true
			if (process.platform === 'win32') return false
			const args = (await amp.$`ps -ww -o args= -p ${process.ppid}`).stdout
			return /\s--no-tui(\s|$)/.test(args) && !/\s(-x|--execute)(\s|$)/.test(args)
		})().catch(() => false))

	// A prompt reaches a runner seconds after it was sent, a thread's first one the latest. A thread's id starts with the
	// time it was made.
	const sentAt = (id: string, first: boolean, created: string | undefined, now: number) => {
		const at = created ? Date.parse(created) : first ? parseInt(id.slice(2, 10) + id.slice(11, 15), 16) : NaN
		return at <= now && now - at < 60_000 ? at / 1000 : undefined
	}

	const within = <T>(ms: number, work: Promise<T>, late: T) =>
		Promise.race([work, new Promise<T>(done => setTimeout(() => done(late), ms))])

	amp.on('agent.start', async (event, ctx) => {
		const id = event.thread.id
		const first = !seen.has(id)
		seen.add(id)
		working.delete(id)
		typed.delete(id)
		if (event.changesWorkflow) return {}
		const prompt = { ev: 'prompt', ...base(id), text: event.message, version }
		const active = amp.activeThread.current
		if (active) {
			// The thread on screen is the person's, any other one in a terminal is a subagent's.
			if (active.id === id) {
				typed.set(id, Promise.resolve(true))
				send(prompt)
			}
			return {}
		}
		// Not awaited, so the agent never waits for Kairos.
		const now = Date.now()
		const remote = async () => {
			if (!(await isRunner()) || (await ctx.thread.parentThreadID())) return false
			const said = await ctx.thread.messages({ limit: 5 }).catch(() => [])
			const created = said.find(m => m.id === event.id)?.createdAt
			send({ ...prompt, via: 'app', sent: sentAt(id, first, created, now) })
			return true
		}
		typed.set(id, within(5000, remote().catch(() => false), false))
		return {}
	})

	amp.on('tool.result', async event => {
		const id = event.thread.id
		// Like the other harnesses, the agent counts as working from its first tool.
		if (!working.has(id) && (await typed.get(id))) {
			working.add(id)
			send({ ev: 'start', ...base(id) })
		}
		if (event.status !== 'done') return
		const commit = event.tool === 'shell_command' && String(event.input.command).includes('commit')
		if (commit || event.tool === 'apply_patch' || event.tool === 'edit_file') {
			send({ ev: 'tool', ...base(id), tool: event.tool, input: event.input, output: event.output })
		}
	})

	amp.on('agent.end', async event => {
		const id = event.thread.id
		working.delete(id)
		const mine = typed.get(id)
		typed.delete(id)
		if (!(await mine)) return
		const reply: string[] = []
		let tools = 0
		let model: string | undefined
		for (const m of event.messages) {
			if (m.role !== 'assistant') continue
			model = m.usage?.model ?? model
			for (const b of m.content) {
				if (b.type === 'text') reply.push(b.text)
				if (b.type === 'tool_use') tools++
			}
		}
		const files = new Set<string>()
		for (const call of amp.helpers.toolCallsInMessages(event.messages)) {
			if (call.result?.status !== 'done') continue
			for (const uri of amp.helpers.filesModifiedByToolCall(call.result) ?? []) files.add(String(uri))
		}
		send({ ev: 'end', ...base(id), reply, tools, files: files.size, model })
	})
}
