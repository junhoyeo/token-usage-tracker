"use client";

import Image from "next/image";
import Link from "next/link";
import styled from "styled-components";
import { wrappedPath } from "@/lib/wrapped/card";

// The profile's selected period can have a different rank. Keep the banner
// independent of that filter and reveal the annual character on the card.
export function ProfileWrappedBanner({ username }: { username: string }) {
  return (
    <Banner href={wrappedPath(username)} prefetch={false}>
      <Title>
        Wrapped
        <Image src="/assets/wrapped-2026/year.webp" width={405} height={143} alt="2026" unoptimized />
      </Title>
      <Action>
        View card
        <svg width="18" height="18" viewBox="0 0 20 20" fill="none" aria-hidden="true">
          <path d="M3 10h14m-6-6 6 6-6 6" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      </Action>
    </Banner>
  );
}

const Title = styled.span`
  display: inline-flex;
  align-items: center;
  gap: 0.3em;
  color: white;
  font-size: clamp(26px, 2.75vw, 40px);
  font-weight: 700;
  letter-spacing: -0.045em;
  line-height: 1;

  img {
    width: 3.5em;
    height: auto;
  }
`;

const Action = styled.span`
  display: inline-flex;
  align-items: center;
  gap: 10px;
  padding: 10px 18px;
  border-radius: 9px;
  background: #f4f6ff;
  color: #101633;
  font-size: 15px;
  font-weight: 650;
  line-height: 20px;
`;

const Banner = styled(Link)`
  display: flex;
  align-items: center;
  justify-content: space-between;
  min-height: clamp(96px, 8.5vw, 124px);
  padding: 14px clamp(22px, 2.6vw, 40px);
  border-radius: 12px;
  background-color: #101736;
  background-image:
    linear-gradient(100deg, #04072c61, transparent 40%),
    url("/assets/wrapped-2026/plush-banner.webp");
  background-position: center, 55% center;
  background-size: cover;
  box-shadow: inset 0 0 0 1px #b4caff42;
  text-decoration: none;

  &:focus-visible {
    outline: 2px solid var(--service-focus);
    outline-offset: 3px;
  }

  @media (hover: hover) and (min-width: 641px) {
    &:hover {
      box-shadow: inset 0 0 0 1px #b4caffaa;
    }
    &:hover ${Action} {
      background: white;
    }
  }

  @media (max-width: 940px) {
    background-image:
      linear-gradient(110deg, #04072ca6, #060f3e6b 40%, transparent 72%),
      url("/assets/wrapped-2026/plush-banner-compact.webp");
  }

  @media (max-width: 640px) {
    flex-direction: column;
    align-items: flex-start;
    justify-content: center;
    gap: 10px;
    padding-inline: clamp(14px, 4vw, 24px);
    background-position: center, calc(55% + 19vw) center;

    ${Title} {
      font-size: clamp(19px, 5.65vw, 28px);
    }
    ${Action} {
      padding: 0;
      gap: 6px;
      background: transparent;
      color: #fff;
      font-size: 14px;
    }
  }
`;
