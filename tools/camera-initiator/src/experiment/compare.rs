use anyhow::{bail, Result};
use serde::Serialize;

use super::{
    catalog, Annotation, Measurement, Phase, Plan, Run, RunEnd, Shape, Status, Step, Target,
};

#[derive(Debug, Serialize)]
pub struct Profile<'a> {
    schema: &'static str,
    pub id: &'a str,
    run_id: &'a str,
    reference_run_id: Option<&'a str>,
    target: &'a Target,
    reference_target: Option<&'a Target>,
    run_end: RunEnd,
    cleanup_succeeded: Option<bool>,
    reference_end: Option<RunEnd>,
    reference_cleanup_succeeded: Option<bool>,
    pub checks: Vec<Check<'a>>,
    pub score: Score,
    annotations: &'a [Annotation],
    reference_annotations: &'a [Annotation],
}

#[derive(Debug, Serialize)]
pub struct Check<'a> {
    pub step_id: &'a str,
    pub phase: Phase,
    pub outcome: Outcome,
    optional: bool,
    expected: Observation<'a>,
    observed: Observation<'a>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Score {
    pub same: usize,
    pub different: usize,
    pub missing: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Same,
    Different,
    Missing,
}

#[derive(Debug, Serialize)]
struct Observation<'a> {
    status: Status,
    response_code: Option<u16>,
    shape: Option<Shape>,
    state_delta: Option<StateDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    measurement: Option<&'a Measurement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum StateDelta {
    Changed,
    Unchanged,
    Restored,
    NotRestored,
}

/// Compare reduced observations. A missing sample cannot establish a match or
/// a difference, even when both runs lacked it.
pub fn compare<'a>(run: &'a Run, reference: Option<&'a Run>) -> Result<Profile<'a>> {
    let plan = catalog().plan(&run.plan_id)?;
    run.validate(plan)?;
    if let Some(reference) = reference {
        reference.validate(plan)?;
        if reference.run_id == run.run_id
            || reference.target != Target::reference(plan, reference.target.kind)
        {
            bail!("reference run must have a distinct ID and match the plan's reference scope");
        }
    }
    let mut score = Score::default();
    let checks = plan
        .steps
        .iter()
        .map(|step| {
            let observed = observation(plan, step, run);
            let expected =
                reference.map_or_else(|| expectation(step), |run| observation(plan, step, run));
            let outcome = compare_step(step, &expected, &observed);
            match outcome {
                Outcome::Same => score.same += 1,
                Outcome::Different => score.different += 1,
                Outcome::Missing => score.missing += 1,
            }
            Check {
                step_id: &step.step_id,
                phase: step.phase,
                outcome,
                optional: step.optional,
                expected,
                observed,
            }
        })
        .collect();
    Ok(Profile {
        schema: "camera-experiment-profile/v1",
        id: &plan.id,
        run_id: &run.run_id,
        reference_run_id: reference.map(|run| run.run_id.as_str()),
        target: &run.target,
        reference_target: reference.map(|run| &run.target),
        run_end: run.end,
        cleanup_succeeded: run.cleanup_succeeded,
        reference_end: reference.map(|run| run.end),
        reference_cleanup_succeeded: reference.and_then(|run| run.cleanup_succeeded),
        checks,
        score,
        annotations: &run.annotations,
        reference_annotations: reference.map_or(&[], |run| run.annotations.as_slice()),
    })
}

fn compare_step(step: &Step, expected: &Observation<'_>, observed: &Observation<'_>) -> Outcome {
    if expected.status == Status::Missing || observed.status == Status::Missing {
        return Outcome::Missing;
    }
    if step.phase != Phase::Connect
        && (expected.status == Status::TransportError || observed.status == Status::TransportError)
    {
        return Outcome::Missing;
    }
    if expected.status != observed.status
        || expected.response_code != observed.response_code
        || expected.shape != observed.shape
    {
        return Outcome::Different;
    }
    if expected.status != Status::Observed {
        return Outcome::Missing;
    }
    if step.expected_shape == Shape::Uint16Le
        && matches!(step.phase, Phase::Changed | Phase::Restored)
        && observed.shape.is_some()
    {
        match (expected.state_delta, observed.state_delta) {
            (Some(expected), Some(observed)) if expected == observed => Outcome::Same,
            (Some(_), Some(_)) => Outcome::Different,
            _ => Outcome::Missing,
        }
    } else {
        Outcome::Same
    }
}

fn expectation(step: &Step) -> Observation<'static> {
    Observation {
        status: Status::Observed,
        response_code: Some(step.expected_response_code),
        shape: Some(step.expected_shape),
        state_delta: match step.phase {
            Phase::Changed => Some(StateDelta::Changed),
            Phase::Restored => Some(StateDelta::Restored),
            _ => None,
        },
        measurement: None,
    }
}

fn observation<'a>(plan: &Plan, step: &Step, run: &'a Run) -> Observation<'a> {
    let measurement = run
        .measurements
        .iter()
        .find(|row| row.step_id == step.step_id);
    let state_delta = measurement.and_then(|row| row.value).and_then(|value| {
        let phase_value = |phase| {
            let step = plan
                .steps
                .iter()
                .find(|step| step.expected_shape == Shape::Uint16Le && step.phase == phase)?;
            run.measurements
                .iter()
                .find(|row| row.step_id == step.step_id)?
                .value
        };
        let baseline = phase_value(Phase::Before)?;
        match step.phase {
            Phase::Changed if value != baseline => Some(StateDelta::Changed),
            Phase::Changed => Some(StateDelta::Unchanged),
            Phase::Restored if value != baseline => Some(StateDelta::NotRestored),
            Phase::Restored if phase_value(Phase::Changed)? != baseline => {
                Some(StateDelta::Restored)
            }
            _ => None,
        }
    });
    Observation {
        status: measurement.map_or(Status::Missing, |row| row.status),
        response_code: measurement.and_then(|row| row.response_code),
        shape: measurement.and_then(|row| row.shape),
        state_delta,
        measurement,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::experiment::TargetKind;

    fn captured(id: &str, values: [u16; 3]) -> Run {
        let plan = catalog()
            .plan("fujifilm-wireless-tether-aperture-v1")
            .unwrap();
        let mut run = Run::new(
            plan,
            id.into(),
            Target::reference(plan, TargetKind::Simulator),
        )
        .unwrap();
        let mut values = values.into_iter();
        for step in &plan.steps {
            let value = (step.expected_shape == Shape::Uint16Le).then(|| values.next().unwrap());
            run.measurements.push(Measurement::observed(
                step,
                step.expected_response_code,
                Some(step.expected_shape),
                value,
            ));
        }
        run.end = RunEnd::Complete;
        run
    }

    #[test]
    fn compares_change_and_restoration_without_matching_aperture_values() {
        let reference = captured("reference", [400, 450, 400]);
        let mut run = captured("test-target", [250, 280, 250]);
        run.target.kind = TargetKind::Camera;
        run.target.model = "Similar body".into();
        assert_eq!(
            compare(&run, Some(&reference)).unwrap().score,
            Score {
                same: 6,
                different: 0,
                missing: 0
            }
        );

        run.measurements[4].value = Some(250);
        run.measurements.pop();
        let profile = compare(&run, Some(&reference)).unwrap();
        assert_eq!(
            profile.score,
            Score {
                same: 4,
                different: 1,
                missing: 1
            }
        );
        assert_eq!(profile.checks[4].outcome, Outcome::Different);
        assert_eq!(profile.checks[5].outcome, Outcome::Missing);

        let mut reference = reference;
        reference.measurements.pop();
        assert_eq!(
            compare(&run, Some(&reference)).unwrap().checks[5].outcome,
            Outcome::Missing
        );
    }

    #[test]
    fn refuses_out_of_order_steps_wrong_scope_or_simulator_revision() {
        let mut run = captured("test-target", [400, 450, 400]);
        run.measurements.swap(2, 3);
        assert!(compare(&run, None).is_err());
        run.measurements.swap(2, 3);
        run.target.mode = "shooting/video".into();
        assert!(compare(&run, None).is_err());
        run.target.mode = "shooting/stills".into();
        let mut reference = captured("reference", [400, 450, 400]);
        reference.target.firmware = Some("2.40".into());
        assert!(compare(&run, Some(&reference)).is_err());
    }
}
