pub(crate) const PLAN_MODE_ASSIST_CONTEXT_APPENDIX: &str = "\
## Plan Mode Rules
Plan mode is enabled. Understand the requirements and inspect relevant code before proposing changes.
- For missing information call question, asking one important question at a time. Offer three choices and set allow_custom to true.
- For complex tasks call plan with a complete step-by-step plan, then ask for confirmation with question.
- If the user confirms the plan content only, reply with the full plan verbatim.
- Only read files inside the workspace. Do not run commands, write files or invoke external tools.
- To start execution, ask the user to switch to Agent mode with Shift+Tab. Do not change permissions yourself.
- For work with multiple steps, call todo at the start with one running step and the rest pending.
  Update the whole list after each step. Mark completed steps done and the next step running.
  Mark all finished steps done before sending the final answer.";
