-- Drives agentic.nvim, an ACP client for Neovim, with no display, as you
-- would at the editor. It opens the project, starts the agent, sends a
-- prompt and allows what the agent asks, then sends a second prompt and
-- cancels its turn while the agent asks again. It writes the chat to a
-- file, and quits once the file `quit` appears, so that the host can look
-- at the session while it is open.
--
-- nvim -l editor.lua <plugin> <agent> <project> <chat> <quit>

local plugin, agent, project, chat, quit = unpack(arg, 1, 5)

-- How long each wait may take, in milliseconds: far past a session's boot
-- and a turn of the fake harness.
local WAIT = 180000

-- What the plugin's hooks reported, in order, each as a name and its data.
local heard = {}

local function hear(name)
    return function(data)
        table.insert(heard, { name = name, data = data })
    end
end

-- The data of the `n`th report named `name`, once there is one.
local function wait_for(name, n, what)
    local found
    local ok = vim.wait(WAIT, function()
        local seen = 0
        for _, report in ipairs(heard) do
            if report.name == name then
                seen = seen + 1
                if seen == n then
                    found = report.data
                    return true
                end
            end
        end
        return false
    end, 50)
    if not ok then
        error("the editor waited in vain for " .. what)
    end
    return found
end

-- The window that shows the plugin's buffer of `filetype`.
local function window(filetype)
    for _, win in ipairs(vim.api.nvim_list_wins()) do
        if vim.bo[vim.api.nvim_win_get_buf(win)].filetype == filetype then
            return win
        end
    end
    error("the editor shows no " .. filetype .. " window")
end

-- Types `keys` in the window of `filetype`, through its mappings.
local function press(filetype, keys)
    vim.api.nvim_set_current_win(window(filetype))
    vim.api.nvim_feedkeys(vim.keycode(keys), "mx", false)
end

-- Writes `text` in the prompt, and submits it as the plugin's mapping does.
local function prompt(text, n)
    local input = vim.api.nvim_win_get_buf(window("AgenticInput"))
    vim.api.nvim_buf_set_lines(input, 0, -1, false, vim.split(text, "\n"))
    press("AgenticInput", "<C-s>")
    wait_for("prompt", n, "prompt " .. n .. " to be sent")
end

-- Fails unless turn `n` ended with an answer, not an error.
local function ended(n)
    local turn = wait_for("turn", n, "turn " .. n .. " to end")
    if not turn.success then
        error("turn " .. n .. " ended with " .. vim.inspect(turn.error))
    end
end

vim.opt.runtimepath:prepend(plugin)
vim.cmd.cd(project)
local agentic = require("agentic")
agentic.setup({
    provider = "ap",
    acp_providers = { ap = { name = "ap acp", command = agent } },
    hooks = {
        on_create_session_response = hear("session"),
        on_prompt_submit = hear("prompt"),
        on_request_permission = hear("question"),
        on_response_complete = hear("turn"),
    },
})

agentic.open({ auto_add_to_context = false })
local session = wait_for("session", 1, "the session to start")
if not session.session_id then
    error("the session didn't start: " .. vim.inspect(session.err))
end

-- The first option is `allow_once`, because the plugin sorts it first.
prompt("put made.txt by the editor\nask to go on", 1)
wait_for("question", 1, "the agent's first question")
press("AgenticChat", "1")
ended(1)

-- The cancel answers the open question as no, and ends the turn.
prompt("ask to wait", 2)
wait_for("question", 2, "the agent's second question")
agentic.stop_generation()
ended(2)

local lines = vim.api.nvim_buf_get_lines(
    vim.api.nvim_win_get_buf(window("AgenticChat")),
    0,
    -1,
    false
)
-- Written whole, and then renamed, so the host never reads half of it.
vim.fn.writefile(lines, chat .. ".part")
assert(vim.uv.fs_rename(chat .. ".part", chat))

if
    not vim.wait(WAIT, function()
        return vim.uv.fs_stat(quit) ~= nil
    end, 100)
then
    error("the editor waited in vain for " .. quit)
end
vim.cmd("qall!")
