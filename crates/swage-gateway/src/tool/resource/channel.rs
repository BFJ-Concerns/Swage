//! The messaging services that can reach an agent, as Settings → Channels
//! reads them and issues the codes that link an account.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const CHANNEL: ResourceRoutes = ResourceRoutes {
    resource: configuration::CHANNEL,
    about: "Read the messaging services, such as Telegram, through which an agent can be \
        reached, and issue a code that links an account on one of them. A linked chat talks to \
        an agent as the person does here, so a code is given to the person who asked for it and \
        to no one else: it links whichever account sends it first, once, within 24 hours. On \
        Telegram the person sends `/link` followed by the code to the bot.\n\n\
        Codes are for Telegram alone: one for any other service is refused, since no other \
        takes one. A code links the chat to the topic and agent its body names, or to the general \
        scope where it names none. A code you issue sends that chat's replies back to the chat \
        alone; one the person issued can send them somewhere else as well. The readings return \
        each service's state, the chats already linked, with the address of any webhook a chat \
        also sends to cut to its origin, and the codes not yet used, with what each links to and \
        when it expires but not the code itself. You are given a code once, in the answer to \
        issuing it, so issue another where one is lost.\n\n\
        It applies when the person asks to reach an agent from a messaging service, or asks \
        which chats are linked.",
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
