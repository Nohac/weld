//! Alternative views of the host's application inventory preserve window identity.
use std::collections::BTreeMap;
use weld_hoist_protocol::device::ApplicationInfo;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Grouping {
    #[default]
    Windows,
    Application,
}

pub struct Group<'a> {
    pub label: &'a str,
    pub windows: Vec<&'a ApplicationInfo>,
}

pub fn groups(applications: &[ApplicationInfo], grouping: Grouping) -> Vec<Group<'_>> {
    match grouping {
        Grouping::Windows => vec![Group {
            label: "Running windows",
            windows: applications.iter().collect(),
        }],
        Grouping::Application => {
            let mut groups = BTreeMap::<&str, Vec<&ApplicationInfo>>::new();
            for application in applications {
                let label = if application.app_id.is_empty() {
                    "Other applications"
                } else {
                    &application.app_id
                };
                groups.entry(label).or_default().push(application);
            }
            groups
                .into_iter()
                .map(|(label, windows)| Group { label, windows })
                .collect()
        }
    }
}

