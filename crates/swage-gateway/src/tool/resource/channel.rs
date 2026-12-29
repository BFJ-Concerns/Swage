//! The messaging services that can reach an agent, as Settings → Channels
//! reads them and issues the codes that link an account.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const CHANNEL: ResourceRoutes = ResourceRoutes {
    resource: configuration::CHANNEL,
    about: "Read the messaging services, such as Telegram, through which an agent can be \
        reached, and issue a code that links an account on one of them. Use it when the \
        person asks to reach an agent from a messaging service, or which chats are linked.\n\n\
        A linked chat talks to an agent as the person does here, and a code links \
        whichever account sends it first, once, within 24 hours, so give it to the person \
        who asked and to no one else. Only Telegram takes one: they send `/link` followed \
        by the code to the bot. It links the chat to the topic and agent the body names, \
        or to the general scope where it names none, and one you issue sends that chat's \
        replies back to it alone. The code is returned once, when it is issued, so issue \
        another where one is lost.",
    about_other_tools: &[],
    operations: &[
        "list_channel_statuses",
        "list_channel_links",
        "list_channel_link_codes",
        "create_channel_link_code",
    ],
    admits: &["create_channel_link_code"],
    limits: |_, _| false,
};
