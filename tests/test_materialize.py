"""Offline compatibility coverage for the real CrewAI constructor."""

from crewai import LLM, Agent, Process, Task

from plugah.materialize import CrewBuilder
from plugah.oag_schema import OAG, BudgetCaps, BudgetModel, OrgMeta


def test_build_crew_uses_supported_verbose_option(monkeypatch):
    monkeypatch.setenv("OTEL_SDK_DISABLED", "true")
    monkeypatch.setenv("CREWAI_DISABLE_TELEMETRY", "true")
    llm = LLM(model="gpt-4o-mini", api_key="offline-test-fixture")
    agent = Agent(role="Writer", goal="Format a fixture", backstory="Offline test", llm=llm)
    task = Task(description="Format a word", expected_output="One word", agent=agent)
    oag = OAG(
        meta=OrgMeta(project_id="fixture", title="Offline fixture"),
        budget=BudgetModel(caps=BudgetCaps(soft_cap_usd=1, hard_cap_usd=2)),
        nodes={},
        edges=[],
    )

    # Use the installed CrewAI model but never start the crew or call the provider.
    crew = CrewBuilder.build_crew({"agent": agent}, {"task": task}, oag)

    assert crew.verbose is True
    assert crew.process == Process.sequential
    assert [item.description for item in crew.tasks] == ["Format a word"]
