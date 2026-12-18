// Example only: replace the account/principal with your deployment values.
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Artifacts::Action::"CreateRepository",
    resource
);
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Artifacts::Action::"ReadRepository",
    resource
);
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Admin::Action::"AccessAdminApi",
    resource
);
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Artifacts::Action::"ReadCapsule",
    resource
);
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Artifacts::Action::"Investigate",
    resource
);
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Artifacts::Action::"UploadAsset",
    resource
);
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Artifacts::Action::"DownloadAsset",
    resource
);
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Artifacts::Action::"PromoteAsset",
    resource
);
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Artifacts::Action::"RevokePromotion",
    resource
);
// IAM administration (HSP-572): the iam-admins group administers
// identities, links, groups, memberships and assignments in acme.
permit(
    principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins",
    action == Iam::Action::"CreateIdentity",
    resource
);
permit(
    principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins",
    action == Iam::Action::"LinkIdentity",
    resource
);
permit(
    principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins",
    action == Iam::Action::"SuspendIdentity",
    resource
);
permit(
    principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins",
    action == Iam::Action::"ReinstateIdentity",
    resource
);
permit(
    principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins",
    action == Iam::Action::"CreateGroup",
    resource
);
permit(
    principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins",
    action == Iam::Action::"ManageMembership",
    resource
);
permit(
    principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins",
    action == Iam::Action::"AssignPolicy",
    resource
);
permit(
    principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins",
    action == Iam::Action::"UnassignPolicy",
    resource
);
