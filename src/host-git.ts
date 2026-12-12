/** Owner-only host execution uses the macOS account's CLI and Git configuration. */
export const HOST_INSTRUCTIONS_VERSION = 'git-cli-v1';
export const HOST_GIT_INSTRUCTIONS = `本轮宿主模式可直接使用系统 git、gh 等 CLI，以及本机账号的个人 Git、SSH 和凭据配置。用户指定 CLI 命令时实际执行该命令，报告真实退出码；不能用 github_api 或 git_push 的结果冒充 CLI 结果。github_api 和 git_push 是可选的宿主工具，不是 Git 操作的必经路径。
推送前核对本地 HEAD、作者和提交者、origin 及远端分支；默认只做快进推送，不强推。推送后核对远端 SHA，并确认本地跟踪引用状态。结果不明时先核对远端，不能直接重推。不要读取或输出凭据。`;

export const HOST_GITHUB_API_DESCRIPTION = 'Optional GitHub REST or GraphQL access with host-managed credentials. In owner host mode, system git and gh CLI are also available; honor a request for the actual CLI command.';
export const HOST_GIT_PUSH_DESCRIPTION = 'Optional host-assisted fast-forward push with remote verification. In owner host mode, system git push is also available; honor a request to use the actual CLI.';
