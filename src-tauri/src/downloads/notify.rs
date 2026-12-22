//! Which download changes deserve a Windows notification, and what it says.

use super::{JobKind, JobState, JobView};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub title: String,
    pub body: String,
}

fn note(title: &str, body: String) -> Option<Note> {
    Some(Note { title: title.into(), body })
}

/// The notification for a job moving from `prev` to its current state, if any. Progress updates,
/// pauses the user asked for and repeated states stay quiet.
pub fn note_for(prev: Option<JobState>, job: &JobView) -> Option<Note> {
    if prev == Some(job.state) {
        return None;
    }
    let t = &job.title;
    match job.state {
        JobState::Active => match (prev, job.kind) {
            (Some(JobState::Paused), _) => note("Download resumed", t.clone()),
            (_, JobKind::Install) => note("Started downloading", t.clone()),
            (_, JobKind::Update) => note("Started updating", t.clone()),
            (_, JobKind::Repair) => note("Verifying files", t.clone()),
        },
        JobState::Done => match job.kind {
            JobKind::Install => note("Ready to play!", format!("{t} finished installing.")),
            JobKind::Update => note("Updated", format!("{t} is up to date.")),
            JobKind::Repair => note("Files verified", format!("{t} is ready to play.")),
        },
        JobState::Failed => note("Download failed", format!("{t}: {}", job.error.as_deref().unwrap_or("something went wrong"))),
        JobState::Paused => job.error.as_ref().map(|e| Note { title: "Download paused".into(), body: format!("{t}: {e}") }),
        JobState::Queued => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloads::{JobKind, JobState, JobView};
    use crate::store::{GameKey, StoreId};

    fn job(kind: JobKind, state: JobState, error: Option<&str>) -> JobView {
        JobView {
            id: 1,
            game: GameKey { store: StoreId::Epic, id: "h".into() },
            title: "Hades".into(),
            state,
            bytes_done: 0,
            bytes_total: 0,
            speed_bps: 0,
            eta_secs: None,
            error: error.map(str::to_string),
            kind,
            dir: String::new(),
        }
    }

    fn n(title: &str, body: &str) -> Option<Note> {
        Some(Note { title: title.into(), body: body.into() })
    }

    #[test]
    fn starting_a_job_announces_what_kind_it_is() {
        assert_eq!(note_for(Some(JobState::Queued), &job(JobKind::Install, JobState::Active, None)), n("Started downloading", "Hades"));
        assert_eq!(note_for(None, &job(JobKind::Update, JobState::Active, None)), n("Started updating", "Hades"));
        assert_eq!(note_for(Some(JobState::Queued), &job(JobKind::Repair, JobState::Active, None)), n("Verifying files", "Hades"));
        assert_eq!(note_for(Some(JobState::Paused), &job(JobKind::Install, JobState::Active, None)), n("Download resumed", "Hades"));
    }

    #[test]
    fn finishing_says_ready_to_play() {
        assert_eq!(note_for(Some(JobState::Active), &job(JobKind::Install, JobState::Done, None)), n("Ready to play!", "Hades finished installing."));
        assert_eq!(note_for(Some(JobState::Active), &job(JobKind::Update, JobState::Done, None)), n("Updated", "Hades is up to date."));
        assert_eq!(note_for(Some(JobState::Active), &job(JobKind::Repair, JobState::Done, None)), n("Files verified", "Hades is ready to play."));
    }

    #[test]
    fn problems_are_reported() {
        assert_eq!(
            note_for(Some(JobState::Active), &job(JobKind::Install, JobState::Failed, Some("sign in again"))),
            n("Download failed", "Hades: sign in again")
        );
        assert_eq!(
            note_for(Some(JobState::Active), &job(JobKind::Install, JobState::Paused, Some("not enough disk space"))),
            n("Download paused", "Hades: not enough disk space")
        );
    }

    #[test]
    fn progress_and_user_actions_stay_quiet() {
        assert_eq!(note_for(Some(JobState::Active), &job(JobKind::Install, JobState::Active, None)), None);
        assert_eq!(note_for(Some(JobState::Active), &job(JobKind::Install, JobState::Paused, None)), None); // user paused
        assert_eq!(note_for(None, &job(JobKind::Install, JobState::Queued, None)), None);
        assert_eq!(note_for(Some(JobState::Done), &job(JobKind::Install, JobState::Done, None)), None);
    }
}
